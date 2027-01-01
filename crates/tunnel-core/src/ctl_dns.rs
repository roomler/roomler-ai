// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `ctl_dns` — the daemon's OWN names (the coordination server behind the
//! control WS and DERP, the STUN/TURN hosts), resolved so that no caller ever
//! waits on a resolver that has stopped answering for a name it has resolved
//! before (#2187).
//!
//! Those names resolve through the OS resolver, and while an exit's DNS steer
//! is in force that means THROUGH the exit. When the exit's DNS stops answering
//! but its carrier stays up, nothing tears the exit down, and every lookup waits
//! out the resolver's whole retry schedule (~11 s per query on Windows). Field:
//! a direct-plane rebuild held the overlay loop for 48 s, and a control WS that
//! dropped could not reconnect at all, because resolving the server went through
//! the same dead exit.
//!
//! Every one of these names is known before any steer exists (the control WS
//! connects before the overlay comes up), so the fix is a memory, not
//! a second resolver: every success is kept, a remembered name is answered at
//! once and refreshed behind the caller, and only a name never resolved waits,
//! and only [`FIRST_LOOKUP_BOUND`].
//!
//! FR-171 — a control WS can stand before the first lookup of its server's name has
//! answered, on an address kept from the last run. That address is known here from
//! then on ([`reached`]): it is old from the start, and any lookup's answer
//! replaces it. What an exit's default route leaves out follows the names here
//! ([`addresses`]), and an address that a connection stands on is known too
//! ([`stands_on`]).
//!
//! FR-48 still holds: within [`TTL`] nothing is looked up at all. Each lookup is
//! a blocking `getaddrinfo` on a thread of its own (#5364), which no stop waits for
//! and whose resolver socket goes with it.
//!
//! #5385 — such a call can last for ever: a server that takes a question over TCP
//! and never answers holds it. So callers join the lookup that is out, but not for
//! ever: after [`fresh_after`] a new one is asked beside it, and the old one is left
//! its thread. The newest answer counts. An older lookup that ends late never
//! replaces it, and helps where nothing newer has answered. After hours of that the
//! next question can be minutes away, and a sign that the resolver answers again makes
//! it due at once ([`due_by_sign`]).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use roomler_os_lookup::due_by_sign;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info};

/// How long an answer is trusted before a refresh is attempted (FR-48).
pub const TTL: Duration = Duration::from_secs(300);
/// The longest a caller waits for a name with nothing remembered.
pub const FIRST_LOOKUP_BOUND: Duration = Duration::from_secs(5);
/// After a refresh fails, how long the last good answer is trusted before the
/// next refresh. Only the newest lookup's failure counts. So an outage costs one
/// lookup a minute for a name that is asked for less often than a lookup lasts, and
/// one each [`JOINED`] for one that is asked for more often.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);

/// A lookup younger than this is always joined.
const JOINED: Duration = Duration::from_secs(5);
/// The names that a connection to a server is dialled by are the way back to it, so
/// a new question about one is never put off for longer than this, for as long as
/// fewer lookups of such names are out than the number beside it.
const DIAL_AT_MOST: [(usize, Duration); 3] = [
    (32, JOINED),
    (96, Duration::from_secs(5 * 60)),
    (256, Duration::from_secs(30 * 60)),
];

/// Who asks for a name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Who {
    /// A dial of a connection to a server.
    Dial,
    Other,
}

/// How old the newest lookup of a name must be before a new one is asked beside it,
/// when its oldest one came `span` before it and `out` lookups of the dialled names
/// have not ended: a quarter of the time that the name has had no answer for, and
/// for a dial at most [`DIAL_AT_MOST`].
///
/// A silent resolver never gets far here, for its lookups end by themselves. With
/// lookups that never end, a quarter leaves about 32 threads a name after a day and
/// 60 after a year. Signs add at most 14 a name to a day of that, and 22 to a year
/// ([`due_by_sign`]).
fn fresh_after(who: Who, out: usize, span: Duration) -> Duration {
    let at_most = DIAL_AT_MOST
        .iter()
        .find(|(fewer, _)| who == Who::Dial && out < *fewer)
        .map_or(Duration::MAX, |(_, at_most)| *at_most);
    (span / 4).min(at_most).max(JOINED)
}

type LookupFuture = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
type LookupFn = Arc<dyn Fn(String) -> LookupFuture + Send + Sync>;
/// When there was last a sign that the resolver answers.
type SignFn = Arc<dyn Fn() -> Option<Instant> + Send + Sync>;
/// What a lookup's callers get: at least one address, or why there is none.
type Answer = Result<Vec<SocketAddr>, Arc<io::Error>>;
/// `None` while nothing has answered.
type Outcome = watch::Receiver<Option<Answer>>;

struct Entry {
    addrs: Vec<SocketAddr>,
    /// Answered from memory, without a lookup, until then.
    until: Instant,
    /// Whether a lookup has said so. Otherwise a connection stands there ([`reached`]).
    looked_up: bool,
    /// Asked for while an exit had the default route ([`ThroughExit`]).
    through_exit: bool,
}

/// A lookup that has not ended.
struct Asked {
    /// Its place in the order in which the name's lookups were started.
    turn: u64,
    since: Instant,
    /// A sign had it asked, and not the rule, which does not count it.
    by_sign: bool,
    through_exit: bool,
    outcome: watch::Sender<Option<Answer>>,
}

#[derive(Default)]
struct Name {
    known: Option<Entry>,
    /// The lookup that `known` is from.
    known_from: u64,
    /// Those that have not ended, the oldest first.
    out: Vec<Asked>,
    /// The last one that was started.
    last: u64,
    dialled: bool,
}

impl Name {
    fn out_by_sign(&self) -> usize {
        self.out.iter().filter(|a| a.by_sign).count()
    }

    /// Keeps the answer of the lookup `turn`, and gives it to everybody who waits for
    /// one that is still out: nothing newer has answered them.
    fn learn(&mut self, turn: u64, addrs: Vec<SocketAddr>, through_exit: bool) {
        for asked in &self.out {
            tell(asked, Ok(addrs.clone()));
        }
        self.known_from = turn;
        self.known = Some(Entry {
            addrs,
            until: Instant::now() + TTL,
            looked_up: true,
            through_exit,
        });
    }
}

type Names = HashMap<String, Name>;

/// The cache, with its lookup injectable for tests. The process uses one
/// ([`resolve`]).
pub struct CtlDns {
    lookup: LookupFn,
    sign: SignFn,
    names: Mutex<Names>,
}

impl CtlDns {
    fn new(lookup: LookupFn, sign: SignFn) -> Arc<Self> {
        Arc::new(Self {
            lookup,
            sign,
            names: Mutex::new(Names::new()),
        })
    }

    fn system() -> Arc<Self> {
        let lookup =
            |hostport: String| -> LookupFuture { Box::pin(roomler_os_lookup::lookup(hostport)) };
        Self::new(Arc::new(lookup), Arc::new(roomler_os_lookup::last_sign))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `hostport` as `host:port`. A remembered answer comes back at once, a
    /// stale one with a refresh started behind it; a name never resolved waits
    /// for its first lookup, at most [`FIRST_LOOKUP_BOUND`]. Empty = no answer.
    async fn resolve(self: &Arc<Self>, hostport: &str, who: Who) -> Vec<SocketAddr> {
        let outcome = {
            let mut names = self.lock();
            let name = names.get(hostport);
            if let Some(known) = name.and_then(|n| n.known.as_ref()) {
                let addrs = known.addrs.clone();
                if Instant::now() >= known.until {
                    let _ = self.ask(&mut names, hostport, who);
                }
                return addrs;
            }
            match name.and_then(|n| n.out.last()) {
                // A dial that gets nothing here asks anew itself (`ask_to_dial`).
                Some(newest) if who == Who::Dial => newest.outcome.subscribe(),
                _ => self.ask(&mut names, hostport, who),
            }
        };
        match tokio::time::timeout(FIRST_LOOKUP_BOUND, answer(outcome)).await {
            Ok(Ok(addrs)) => addrs,
            _ => Vec::new(),
        }
    }

    /// The second step of a dial, when [`Self::resolve`] has nothing: the OS asked
    /// anew, by the rule of [`fresh_after`], and waited for without a limit. The
    /// dial has its own.
    async fn ask_to_dial(self: &Arc<Self>, hostport: &str) -> io::Result<Vec<SocketAddr>> {
        let outcome = {
            let mut names = self.lock();
            if let Some(known) = names.get(hostport).and_then(|n| n.known.as_ref()) {
                return Ok(known.addrs.clone());
            }
            self.ask(&mut names, hostport, Who::Dial)
        };
        answer(outcome)
            .await
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))
    }

    /// The answer just failed the caller (every address refused or timed out):
    /// stop trusting it, and look again behind the caller. Its next attempt
    /// gets whatever the lookup finds, or the same answer if it finds nothing.
    fn distrust(self: &Arc<Self>, hostport: &str) {
        let mut names = self.lock();
        let known = names.get_mut(hostport).and_then(|n| n.known.as_mut());
        let Some(known) = known else {
            return;
        };
        known.until = Instant::now();
        let _ = self.ask(&mut names, hostport, Who::Dial);
    }

    /// What [`reached`] does.
    fn reached(&self, hostport: &str, addr: SocketAddr) {
        let mut names = self.lock();
        let name = names.entry(hostport.to_string()).or_default();
        if name.known.is_some() {
            return;
        }
        // Whoever waits for the first lookup has an address now. `known_from` stays
        // before every lookup, those that are out included.
        for asked in &name.out {
            tell(asked, Ok(vec![addr]));
        }
        name.known = Some(Entry {
            addrs: vec![addr],
            until: Instant::now(),
            looked_up: false,
            through_exit: false,
        });
    }

    /// What [`addresses`] does.
    fn addresses(self: &Arc<Self>, hostport: &str) -> Addresses {
        let mut names = self.lock();
        let Some(known) = names.get(hostport).and_then(|n| n.known.as_ref()) else {
            return Addresses::default();
        };
        let now = Addresses {
            ips: known.addrs.iter().map(|a| a.ip().to_canonical()).collect(),
            through_exit: known.through_exit,
        };
        if !known.looked_up && Instant::now() >= known.until {
            let _ = self.ask(&mut names, hostport, Who::Other);
        }
        now
    }

    /// Joins the newest lookup of `hostport` that is out, or starts one beside it
    /// ([`fresh_after`], [`due_by_sign`]).
    fn ask(self: &Arc<Self>, names: &mut Names, hostport: &str, who: Who) -> Outcome {
        names.entry(hostport.to_string()).or_default().dialled |= who == Who::Dial;
        let dialled = names.values().filter(|n| n.dialled);
        let of_dialled: usize = dialled.map(|n| n.out.len() - n.out_by_sign()).sum();
        let name = names.entry(hostport.to_string()).or_default();
        let mut by_sign = false;
        if let (Some(oldest), Some(newest)) = (name.out.first(), name.out.last()) {
            let span = newest.since.duration_since(oldest.since);
            if newest.since.elapsed() < fresh_after(who, of_dialled, span) {
                by_sign = due_by_sign(newest.since, name.out_by_sign(), (self.sign)());
                if !by_sign {
                    return newest.outcome.subscribe();
                }
            }
            let (out, oldest_s) = (name.out.len(), oldest.since.elapsed().as_secs());
            // Longer than a resolver that says nothing at all holds one.
            if oldest_s >= 60 {
                info!(%hostport, out, oldest_s, "ctl_dns: asking anew beside lookups that do not end");
            }
        }
        name.last += 1;
        let turn = name.last;
        let (outcome, told) = watch::channel(None);
        name.out.push(Asked {
            turn,
            since: Instant::now(),
            by_sign,
            through_exit: ThroughExit::now(),
            outcome,
        });
        let this = Arc::clone(self);
        let key = hostport.to_string();
        let lookup = (self.lookup)(key.clone());
        tokio::spawn(async move {
            let found = lookup.await;
            this.settle(&key, turn, found);
        });
        told
    }

    /// The lookup `turn` of `hostport` has ended.
    fn settle(&self, hostport: &str, turn: u64, found: io::Result<Vec<SocketAddr>>) {
        let mut names = self.lock();
        let Some(name) = names.get_mut(hostport) else {
            return;
        };
        let Some(at) = name.out.iter().position(|a| a.turn == turn) else {
            return;
        };
        let ended = name.out.remove(at);
        let found = found.and_then(|addrs| {
            // What `TcpStream::connect` says of a name with no address.
            let none = "could not resolve to any address";
            let none = || io::Error::new(io::ErrorKind::InvalidInput, none);
            (!addrs.is_empty()).then_some(addrs).ok_or_else(none)
        });
        match found {
            Ok(addrs) if turn > name.known_from => {
                debug!(%hostport, count = addrs.len(), "ctl_dns: resolved");
                tell(&ended, Ok(addrs.clone()));
                name.learn(turn, addrs, ended.through_exit);
            }
            Ok(_) => debug!(%hostport, "ctl_dns: an old lookup's answer came after a newer one's"),
            Err(e) => {
                // An older one says nothing about the resolver as it is now.
                if turn == name.last
                    && let Some(known) = &mut name.known
                {
                    known.until = Instant::now() + RETRY_AFTER;
                    info!(
                        %hostport,
                        retry_s = RETRY_AFTER.as_secs(),
                        "ctl_dns: lookup failed — serving the last good answer"
                    );
                }
                tell(&ended, Err(Arc::new(e)));
                if name.known.is_none() && name.out.is_empty() {
                    names.remove(hostport);
                }
            }
        }
    }
}

/// Answers whoever waits for `asked`. The first answer counts.
fn tell(asked: &Asked, answer: Answer) {
    asked.outcome.send_if_modified(|told| {
        if told.is_some() {
            return false;
        }
        *told = Some(answer);
        true
    });
}

/// The answer of a lookup, however long it takes.
async fn answer(mut outcome: Outcome) -> Answer {
    let gone = |_| Arc::new(io::Error::other("the lookup ended without an answer"));
    let told = outcome.wait_for(Option::is_some).await.map_err(gone)?;
    told.clone().expect("waited for")
}

fn global() -> &'static Arc<CtlDns> {
    static GLOBAL: OnceLock<Arc<CtlDns>> = OnceLock::new();
    GLOBAL.get_or_init(CtlDns::system)
}

/// The addresses of `hostport` (`host:port`), from the process's memory. A
/// remembered answer comes back at once, a stale one with a refresh started behind
/// it; a name never resolved waits for its lookup, at most [`FIRST_LOOKUP_BOUND`].
/// Empty = no answer.
pub async fn resolve(hostport: &str) -> Vec<SocketAddr> {
    global().resolve(hostport, Who::Other).await
}

/// [`resolve`] for a dial of a connection to a server: the way back to it, so a new
/// question is put off least. Empty = ask on with [`ask_to_dial`].
pub async fn resolve_to_dial(hostport: &str) -> Vec<SocketAddr> {
    global().resolve(hostport, Who::Dial).await
}

/// The second step of a dial, for a name that [`resolve_to_dial`] has nothing for:
/// the OS is asked anew, on a thread that no stop waits for (#5385), and what it
/// says is remembered. No limit of its own: the dial has one.
pub async fn ask_to_dial(hostport: &str) -> io::Result<Vec<SocketAddr>> {
    global().ask_to_dial(hostport).await
}

/// The answer just failed a dial (every address refused or timed out): stop
/// trusting it, and look again behind the caller. Its next attempt gets whatever
/// the lookup finds, or the same answer if it finds nothing.
pub fn distrust(hostport: &str) {
    global().distrust(hostport)
}

/// Whether an address of `hostport` is known, however old.
pub fn knows(hostport: &str) -> bool {
    let names = global().lock();
    names.get(hostport).is_some_and(|n| n.known.is_some())
}

/// FR-171 — a connection to `hostport` stands on `addr` while no lookup of its name
/// has answered. The caller has seen the server prove its NAME there (TLS). Whoever
/// asks from now on gets that address at once, with a lookup behind it, and the
/// answer of any lookup replaces it, also of one that is out already. Nothing where
/// an address is known.
pub fn reached(hostport: &str, addr: SocketAddr) {
    global().reached(hostport, addr)
}

/// What is known of a name's addresses ([`addresses`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Addresses {
    pub ips: Vec<IpAddr>,
    /// The lookup was asked while an exit had the default route, so what answered it
    /// may be on the exit's side, and mean an address that is on that side too.
    pub through_exit: bool,
}

/// FR-171 — the addresses of `hostport` as they are known now, for what has to follow
/// them (an exit's default route leaves them out). Nobody waits here. As long as no
/// lookup has answered yet, one is asked for behind the caller: nobody else asks while
/// the connection stands.
pub fn addresses(hostport: &str) -> Addresses {
    global().addresses(hostport)
}

/// How many connections of this process to its servers stand on each address.
fn standing() -> std::sync::MutexGuard<'static, HashMap<IpAddr, usize>> {
    static STANDING: OnceLock<Mutex<HashMap<IpAddr, usize>>> = OnceLock::new();
    let standing = STANDING.get_or_init(Default::default);
    standing.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection stands on an address for as long as this lives ([`stands_on`]).
#[must_use = "the address is in use for as long as this lives"]
#[derive(Debug)]
pub struct StandsOn(IpAddr);

impl Drop for StandsOn {
    fn drop(&mut self) {
        let mut standing = standing();
        if let Some(count) = standing.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                standing.remove(&self.0);
            }
        }
    }
}

/// FR-171 — a connection to a server of ours stands on `address`: whatever its name's
/// lookups say from now on, the way there stays as it is ([`in_use`]).
pub fn stands_on(address: IpAddr) -> StandsOn {
    let address = address.to_canonical();
    *standing().entry(address).or_default() += 1;
    StandsOn(address)
}

/// Whether a connection of ours stands on `address` ([`stands_on`]).
pub fn in_use(address: IpAddr) -> bool {
    standing().contains_key(&address.to_canonical())
}

/// How many exits have the default route.
static THROUGH_EXIT: AtomicUsize = AtomicUsize::new(0);

/// An exit has this host's default route for as long as this lives, and lookups go
/// through it.
#[derive(Debug)]
pub struct ThroughExit(());

impl ThroughExit {
    pub fn begin() -> Self {
        THROUGH_EXIT.fetch_add(1, Ordering::SeqCst);
        Self(())
    }

    fn now() -> bool {
        THROUGH_EXIT.load(Ordering::SeqCst) > 0
    }
}

impl Drop for ThroughExit {
    fn drop(&mut self) {
        THROUGH_EXIT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Record an answer learned some other way, trusted for [`TTL`]. Its test use
/// is a name no resolver will ever answer, served from memory.
pub fn remember(hostport: &str, addrs: &[SocketAddr]) {
    if addrs.is_empty() {
        return;
    }
    let mut names = global().lock();
    let name = names.entry(hostport.to_string()).or_default();
    name.learn(name.last, addrs.to_vec(), ThroughExit::now());
}

/// `host:port` for `host`, bracketing a v6 literal.
pub fn hostport(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod os_resolver_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// A lookup that answers `answer` after `delay` (None = never answers),
    /// counting its calls.
    fn fake(
        delay: Option<Duration>,
        answer: std::io::Result<Vec<SocketAddr>>,
    ) -> (Arc<CtlDns>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let answer = Arc::new(answer.map_err(|e| e.kind()));
        let lookup = move |_hostport: String| -> LookupFuture {
            counter.fetch_add(1, Ordering::SeqCst);
            let answer = Arc::clone(&answer);
            Box::pin(async move {
                match delay {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
                answer.as_ref().clone().map_err(std::io::Error::from)
            })
        };
        (CtlDns::new(Arc::new(lookup), Arc::new(|| None)), calls)
    }

    fn remember(dns: &Arc<CtlDns>, hostport: &str, addrs: &[SocketAddr], until: Instant) {
        let mut names = dns.lock();
        let name = names.entry(hostport.to_string()).or_default();
        name.known = Some(Entry {
            addrs: addrs.to_vec(),
            until,
            looked_up: true,
            through_exit: false,
        });
    }

    /// FR-48 — a fresh answer is served without any lookup.
    #[tokio::test(start_paused = true)]
    async fn a_fresh_answer_needs_no_lookup() {
        let (dns, calls) = fake(Some(Duration::ZERO), Ok(vec![addr("192.0.2.1:443")]));
        let first = dns.resolve("server.example:443", Who::Other).await;
        assert_eq!(first, vec![addr("192.0.2.1:443")]);
        for _ in 0..5 {
            assert_eq!(dns.resolve("server.example:443", Who::Other).await, first);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one lookup per TTL");
    }

    /// #2187 — the field case. The exit's DNS has died (the lookup never
    /// answers) and the answer is past its TTL: the caller gets the last good
    /// answer AT ONCE, and callers in the meantime share one lookup.
    #[tokio::test(start_paused = true)]
    async fn a_dead_resolver_never_delays_a_remembered_name() {
        let (dns, calls) = fake(None, Ok(vec![]));
        let good = [addr("192.0.2.7:3478")];
        remember(&dns, "coturn.example:3478", &good, Instant::now());

        let started = tokio::time::Instant::now();
        for _ in 0..3 {
            assert_eq!(
                dns.resolve("coturn.example:3478", Who::Other).await,
                good.to_vec()
            );
        }
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "the caller must not wait on the dead lookup"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one lookup in flight, shared"
        );
    }

    /// A refresh that fails keeps the last good answer and does not look again
    /// before [`RETRY_AFTER`].
    #[tokio::test(start_paused = true)]
    async fn a_failed_refresh_keeps_the_answer_and_waits_before_retrying() {
        let (dns, calls) = fake(
            Some(Duration::from_secs(11)),
            Err(std::io::ErrorKind::TimedOut.into()),
        );
        let good = [addr("192.0.2.9:443")];
        remember(&dns, "server.example:443", &good, Instant::now());

        assert_eq!(
            dns.resolve("server.example:443", Who::Other).await,
            good.to_vec()
        );
        tokio::time::sleep(Duration::from_secs(12)).await; // the refresh fails
        assert_eq!(
            dns.resolve("server.example:443", Who::Other).await,
            good.to_vec()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no new lookup inside RETRY_AFTER"
        );
    }

    /// A name never resolved waits for its first lookup, at most
    /// [`FIRST_LOOKUP_BOUND`]; an answer that lands later is kept.
    #[tokio::test(start_paused = true)]
    async fn a_name_never_resolved_waits_bounded_and_keeps_a_late_answer() {
        let (dns, calls) = fake(
            Some(Duration::from_secs(8)),
            Ok(vec![addr("192.0.2.3:443")]),
        );
        let started = tokio::time::Instant::now();
        assert!(dns.resolve("late.example:443", Who::Other).await.is_empty());
        assert_eq!(started.elapsed(), FIRST_LOOKUP_BOUND);
        tokio::time::sleep(Duration::from_secs(4)).await; // the lookup lands
        assert_eq!(
            dns.resolve("late.example:443", Who::Other).await,
            vec![addr("192.0.2.3:443")]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A failed first lookup caches nothing: the next call asks again.
    #[tokio::test(start_paused = true)]
    async fn a_failed_first_lookup_is_not_remembered() {
        let (dns, calls) = fake(
            Some(Duration::ZERO),
            Err(std::io::ErrorKind::NotFound.into()),
        );
        assert!(dns.resolve("nx.example:443", Who::Other).await.is_empty());
        assert!(dns.resolve("nx.example:443", Who::Other).await.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// An answer the caller could not use (every address refused) is no
    /// longer trusted: the next call starts a refresh.
    #[tokio::test(start_paused = true)]
    async fn distrust_starts_a_refresh() {
        let (dns, calls) = fake(Some(Duration::ZERO), Ok(vec![addr("192.0.2.4:443")]));
        remember(
            &dns,
            "moved.example:443",
            &[addr("192.0.2.99:443")],
            Instant::now() + TTL,
        );
        dns.distrust("moved.example:443");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            dns.resolve("moved.example:443", Who::Other).await,
            vec![addr("192.0.2.4:443")]
        );
    }

    /// A resolver by hand: each lookup lasts until the test ends it by its number, or
    /// for ever.
    #[derive(Default)]
    struct ByHand(Mutex<Vec<Option<End>>>, Mutex<Option<Instant>>);
    type End = oneshot::Sender<io::Result<Vec<SocketAddr>>>;

    impl ByHand {
        fn dns() -> (Arc<CtlDns>, Arc<Self>) {
            let hand = Arc::new(Self::default());
            let asked = Arc::clone(&hand);
            let lookup = move |_: String| -> LookupFuture {
                let (end, ended) = oneshot::channel();
                asked.0.lock().unwrap().push(Some(end));
                Box::pin(async move { ended.await.unwrap() })
            };
            let signs = Arc::clone(&hand);
            let sign = move || *signs.1.lock().unwrap();
            (CtlDns::new(Arc::new(lookup), Arc::new(sign)), hand)
        }

        /// The network changes, or another name has an answer.
        fn sign(&self) {
            *self.1.lock().unwrap() = Some(Instant::now());
        }

        fn asked(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        /// Ends the lookup `n`, counted from 1, and lets its caller take it in.
        async fn end(&self, n: usize, found: io::Result<Vec<SocketAddr>>) {
            let end = self.0.lock().unwrap()[n - 1].take().expect("not ended yet");
            end.send(found).unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    const SERVER: &str = "server.example:443";

    /// One of the addresses that are kept for documents.
    fn server_at(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 443))
    }

    async fn later(seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }

    /// #5385 — the device that stayed away. A lookup of the server's name never ends,
    /// the resolver is well again, and the server has a new address: the next dial asks
    /// anew, and the one after it goes to the new address. It always gets the old
    /// address at once, as before.
    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_never_ends_does_not_keep_a_dial_from_asking_anew() {
        let (dns, hand) = ByHand::dns();
        let (old, new) = (server_at(1), server_at(2));
        remember(&dns, SERVER, &[old], Instant::now());
        let began = Instant::now();
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [old]);
        dns.distrust(SERVER);
        assert_eq!(hand.asked(), 1, "the second caller joins the first");
        later(4).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [old]);
        assert_eq!(hand.asked(), 1, "it may still end by itself");
        later(1).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [old]);
        assert_eq!(hand.asked(), 2, "asked anew");
        assert_eq!(began.elapsed(), Duration::from_secs(5), "nobody has waited");
        hand.end(2, Ok(vec![new])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [new]);
    }

    /// #5385 — the late answer of an old lookup never replaces a newer one's, and its
    /// failure does not put off the next question.
    #[tokio::test(start_paused = true)]
    async fn a_late_answer_never_replaces_a_newer_one() {
        let (dns, hand) = ByHand::dns();
        let (old, new) = (server_at(1), server_at(2));
        remember(&dns, SERVER, &[old], Instant::now());
        for asked in 1..=4 {
            dns.distrust(SERVER);
            assert_eq!(hand.asked(), asked);
            later(5).await;
        }
        hand.end(3, Ok(vec![new])).await;
        hand.end(1, Ok(vec![old])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [new]);
        // The newest answer counts, also after an older one.
        hand.end(4, Ok(vec![old])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [old]);

        // The answer has had its time. The second lookup fails at last: it was asked
        // before the answer, so the next caller still asks at once.
        later(TTL.as_secs()).await;
        hand.end(2, Err(io::ErrorKind::TimedOut.into())).await;
        assert_eq!(dns.resolve(SERVER, Who::Other).await, [old]);
        assert_eq!(hand.asked(), 5);
        // The newest one's failure does put it off, as before.
        hand.end(5, Err(io::ErrorKind::TimedOut.into())).await;
        assert_eq!(dns.resolve(SERVER, Who::Other).await, [old]);
        assert_eq!(hand.asked(), 5);
    }

    /// #5385 — an old lookup that ends well helps everybody where nothing newer has
    /// answered: also the dial that waits for the newer one.
    #[tokio::test(start_paused = true)]
    async fn an_old_lookup_that_ends_well_helps_whoever_waits_for_a_newer_one() {
        let (dns, hand) = ByHand::dns();
        assert!(dns.resolve(SERVER, Who::Dial).await.is_empty());
        let dial = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { dns.ask_to_dial(SERVER).await }
        });
        later(1).await;
        assert_eq!(hand.asked(), 2);
        let found = [server_at(1)];
        hand.end(1, Ok(found.to_vec())).await;
        assert_eq!(dial.await.unwrap().unwrap(), found);
        // It is remembered, and the newer one's failure takes nothing away.
        hand.end(2, Err(io::ErrorKind::TimedOut.into())).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, found);
        assert_eq!(hand.asked(), 2);
    }

    /// FR-171 — the address that a connection stands on, before any lookup has answered:
    /// everybody gets it at once, those too who wait already, and the lookup goes on
    /// behind them. Its answer replaces the address, though it was asked before.
    #[tokio::test(start_paused = true)]
    async fn an_address_that_was_reached_is_known_until_a_lookup_answers() {
        let (dns, hand) = ByHand::dns();
        let (stands_on, answer) = (server_at(1), server_at(2));
        assert!(dns.resolve(SERVER, Who::Dial).await.is_empty());
        let waits = tokio::spawn({
            let dns = Arc::clone(&dns);
            async move { dns.ask_to_dial(SERVER).await }
        });
        later(1).await;
        assert_eq!(hand.asked(), 2);

        dns.reached(SERVER, stands_on);
        let told = tokio::time::timeout(Duration::from_secs(1), waits).await;
        assert_eq!(told.expect("at once").unwrap().unwrap(), [stands_on]);
        let at = Instant::now();
        assert_eq!(dns.resolve(SERVER, Who::Other).await, [stands_on]);
        assert_eq!(at.elapsed(), Duration::ZERO, "nobody waits");
        assert_eq!(hand.asked(), 2, "the newest lookup is joined");
        later(5).await;
        assert_eq!(dns.resolve(SERVER, Who::Other).await, [stands_on]);
        assert_eq!(hand.asked(), 3, "it is old from the start");

        // The very first lookup answers at last.
        hand.end(1, Ok(vec![answer])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [answer]);
    }

    /// FR-171 — a lookup's answer is worth more than an address that was reached, and an
    /// address that failed a dial is looked up again like any other.
    #[tokio::test(start_paused = true)]
    async fn an_address_that_was_reached_gives_way_like_any_other() {
        let (dns, hand) = ByHand::dns();
        let (stands_on, answer) = (server_at(1), server_at(2));
        dns.reached(SERVER, stands_on);
        assert_eq!(hand.asked(), 0, "nothing is asked for it");
        dns.distrust(SERVER);
        assert_eq!(hand.asked(), 1);
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [stands_on]);
        hand.end(1, Ok(vec![answer])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [answer]);

        dns.reached(SERVER, stands_on);
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [answer]);
        assert_eq!(hand.asked(), 1, "the answer keeps its time");
    }

    /// FR-171 — what follows a name's addresses asks for them and waits for nobody. As
    /// long as only a connection has said where the server is, that keeps a lookup going:
    /// one at a time, and after one that failed the next in a minute. Once a lookup has
    /// answered, nothing more is asked here, however old the answer.
    #[tokio::test(start_paused = true)]
    async fn whoever_follows_a_name_has_it_looked_up_until_there_is_an_answer() {
        let (dns, hand) = ByHand::dns();
        assert_eq!(dns.addresses(SERVER), Addresses::default());
        assert_eq!(hand.asked(), 0, "a name nobody has dialled");
        dns.reached(SERVER, server_at(1));
        let ips = |dns: &Arc<CtlDns>| dns.addresses(SERVER).ips;
        for _ in 0..3 {
            assert_eq!(ips(&dns), [server_at(1).ip()]);
        }
        assert_eq!(hand.asked(), 1);
        hand.end(1, Err(io::ErrorKind::TimedOut.into())).await;
        for _ in 0..11 {
            assert_eq!(ips(&dns), [server_at(1).ip()]);
            later(5).await;
        }
        assert_eq!(hand.asked(), 1, "it has just failed");
        later(5).await;
        ips(&dns);
        assert_eq!(hand.asked(), 2);

        hand.end(2, Ok(vec![server_at(2), server_at(3)])).await;
        for _ in 0..3 {
            assert_eq!(ips(&dns), [server_at(2).ip(), server_at(3).ip()]);
            later(TTL.as_secs()).await;
        }
        assert_eq!(hand.asked(), 2);
    }

    /// FR-171 — an answer is of the side that it was asked from, whenever it comes: a
    /// lookup asked while an exit had the default route, answered after that. One asked
    /// while none had it says that.
    #[tokio::test(start_paused = true)]
    async fn an_answer_says_whether_it_was_asked_through_an_exit() {
        let (dns, hand) = ByHand::dns();
        dns.reached(SERVER, server_at(1));
        dns.distrust(SERVER);
        later(JOINED.as_secs()).await;
        let exit = ThroughExit::begin();
        dns.distrust(SERVER);
        drop(exit);
        let asked = |a: &Asked| a.through_exit;
        let asked: Vec<bool> = dns.lock()[SERVER].out.iter().map(asked).collect();
        // Another test of this process can have an exit of its own for a moment.
        assert!(asked.len() == 2 && asked[1], "{asked:?}");
        for (n, through_exit) in asked.into_iter().enumerate() {
            hand.end(n + 1, Ok(vec![server_at(9)])).await;
            assert_eq!(dns.addresses(SERVER).through_exit, through_exit, "{n}");
        }

        let since = std::time::Instant::now();
        loop {
            let (dns, _hand) = ByHand::dns();
            dns.reached(SERVER, server_at(1));
            dns.distrust(SERVER);
            if !dns.lock()[SERVER].out[0].through_exit {
                break;
            }
            assert!(since.elapsed() < Duration::from_secs(10), "never without");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// FR-171 — an address is in use for as long as a connection stands on it, whichever
    /// of several, and in whichever form it was written.
    #[test]
    fn an_address_is_in_use_until_the_last_connection_there_ends() {
        let (address, mapped) = ("198.51.100.77", "::ffff:198.51.100.77");
        let (address, mapped): (IpAddr, IpAddr) =
            (address.parse().unwrap(), mapped.parse().unwrap());
        assert!(!in_use(address));
        let (control, derp) = (stands_on(address), stands_on(mapped));
        drop(control);
        assert!(in_use(address) && in_use(mapped));
        drop(derp);
        assert!(!in_use(address) && !in_use(mapped));
    }

    /// #5385 — a dial by a name that nothing has resolved: it waits as long as before
    /// for the lookup that is out, then asks anew without a limit, and says what the
    /// OS said.
    #[tokio::test(start_paused = true)]
    async fn a_dial_by_an_unknown_name_asks_at_the_times_it_always_did() {
        let (dns, hand) = ByHand::dns();
        for dial in 0..3 {
            let began = Instant::now();
            assert!(dns.resolve(SERVER, Who::Dial).await.is_empty());
            assert_eq!(began.elapsed(), FIRST_LOOKUP_BOUND);
            // The first dial starts the one that the others wait for.
            assert_eq!(hand.asked(), 1 + dial);
            let ask = tokio::time::timeout(Duration::from_secs(25), dns.ask_to_dial(SERVER));
            assert!(ask.await.is_err(), "the dial's own limit");
            assert_eq!(hand.asked(), 2 + dial);
            later(60).await;
        }
        let (asked, _) = tokio::join!(dns.ask_to_dial(SERVER), async {
            later(1).await;
            let none = io::Error::new(io::ErrorKind::NotFound, "no such name");
            hand.end(5, Err(none)).await;
        });
        let failed = asked.unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::NotFound);
        assert_eq!(failed.to_string(), "no such name");
        // An answer with no address in it is none, in the words of a connect by name.
        let (asked, _) = tokio::join!(dns.ask_to_dial(SERVER), async {
            later(6).await;
            hand.end(6, Ok(vec![])).await;
        });
        assert_eq!(asked.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    /// #5385 — what is left behind has a bound. A resolver whose lookups never end, a
    /// dial every 35 s and another caller every 5 s, for a day.
    #[tokio::test(start_paused = true)]
    async fn lookups_that_never_end_stay_few_for_a_day() {
        const RELAY: &str = "relay.example:3478";
        let (dns, hand) = ByHand::dns();
        let known = [server_at(1)];
        remember(&dns, SERVER, &known, Instant::now());
        remember(&dns, RELAY, &known, Instant::now());
        let mut longest = Duration::ZERO;
        let (mut asked, mut at) = (0, Instant::now());
        for tick in 0..86_400 / 5 {
            dns.resolve(RELAY, Who::Other).await;
            if tick % 7 == 0 {
                dns.resolve(SERVER, Who::Dial).await;
            }
            let out = |name: &str| dns.lock()[name].out.len();
            if out(SERVER) > asked {
                asked = out(SERVER);
                longest = longest.max(at.elapsed());
                at = Instant::now();
            }
            later(5).await;
        }
        let relay = dns.lock()[RELAY].out.len();
        eprintln!("a day: {asked} for the dial, at most {longest:?} apart; {relay} for the relay");
        assert_eq!(asked + relay, hand.asked());
        assert!((96..160).contains(&asked), "{asked} for the dial");
        assert!(relay < 48, "{relay} for the relay");
        assert!(longest <= Duration::from_secs(31 * 60), "{longest:?}");
    }

    /// #5522 — hours of lookups that never end, and then DNS is well. The rule would
    /// have the next dial wait for minutes: a sign that the resolver answers has it ask
    /// at once, one lookup a sign.
    #[tokio::test(start_paused = true)]
    async fn a_sign_that_the_resolver_answers_makes_the_next_dial_ask_at_once() {
        let (dns, hand) = ByHand::dns();
        let (old, new) = (server_at(1), server_at(2));
        remember(&dns, SERVER, &[old], Instant::now());
        // Until the rule has just asked one more, after 20 hours.
        let mut asked = 0;
        for tick in 0.. {
            dns.distrust(SERVER);
            if tick > 20 * 3600 / 5 && hand.asked() > asked {
                break;
            }
            asked = hand.asked();
            later(5).await;
        }
        asked = hand.asked();
        later(60).await;
        dns.distrust(SERVER);
        assert_eq!(hand.asked(), asked, "the rule waits for minutes");
        hand.sign();
        dns.distrust(SERVER);
        assert_eq!(hand.asked(), asked + 1, "a sign");
        later(60).await;
        dns.distrust(SERVER);
        assert_eq!(hand.asked(), asked + 1, "one lookup a sign");
        hand.end(asked + 1, Ok(vec![new])).await;
        assert_eq!(dns.resolve(SERVER, Who::Dial).await, [new]);
    }

    /// #5522 — the daemon's own cache is told of the sign that `os-lookup` noted last,
    /// also of one that came after the cache was made.
    #[test]
    fn the_daemons_cache_hears_the_last_sign() {
        use roomler_os_lookup::{last_sign, network_changed};
        let dns = CtlDns::system();
        network_changed();
        std::thread::sleep(Duration::from_millis(5));
        // Another test can note one between two readings.
        let (heard, last) = loop {
            let (before, heard, after) = (last_sign(), (dns.sign)(), last_sign());
            if before == after {
                break (heard, after);
            }
        };
        assert!(last.is_some());
        assert_eq!(heard, last);
    }

    /// #5522 — a network that comes and goes every second for a day, a dial and another
    /// caller every second, and lookups that never end: the questions stay as far apart
    /// as ever, and the signs add few to those the rule leaves behind.
    #[tokio::test(start_paused = true)]
    async fn a_network_that_flaps_all_day_adds_few_lookups() {
        const RELAY: &str = "relay.example:3478";
        let (dns, hand) = ByHand::dns();
        let (calm, _calm) = ByHand::dns();
        for dns in [&dns, &calm] {
            remember(dns, SERVER, &[server_at(1)], Instant::now());
            remember(dns, RELAY, &[server_at(1)], Instant::now());
        }
        for _ in 0..86_400 {
            hand.sign();
            for dns in [&dns, &calm] {
                dns.distrust(SERVER);
                dns.resolve(RELAY, Who::Other).await;
            }
            later(1).await;
        }
        for name in [SERVER, RELAY] {
            let names = dns.lock();
            let out = &names[name].out;
            let (all, by_sign) = (out.len(), names[name].out_by_sign());
            let nearest = out.windows(2).map(|w| w[1].since - w[0].since).min();
            let quiet = calm.lock()[name].out.len();
            eprintln!("a day of {name}: {all}, {by_sign} by a sign; {quiet} without signs");
            assert!((1..=14).contains(&by_sign), "{by_sign} by a sign");
            assert!(all <= quiet + 14, "{all}, and {quiet} without signs");
            assert!(nearest >= Some(JOINED), "{nearest:?}");
        }
    }

    /// #5385 — a resolver that says nothing at all, whose lookups end by themselves
    /// after 10 to 30 s, never has more than some of them out.
    #[tokio::test(start_paused = true)]
    async fn a_silent_resolver_has_few_lookups_out() {
        for (lasts, most) in [(10, 3), (30, 7)] {
            let (dns, _) = fake(
                Some(Duration::from_secs(lasts)),
                Err(io::ErrorKind::TimedOut.into()),
            );
            remember(&dns, SERVER, &[server_at(1)], Instant::now());
            for _ in 0..600 {
                dns.distrust(SERVER);
                let out = dns.lock()[SERVER].out.len();
                assert!(out <= most, "{out} out, each for {lasts} s");
                later(1).await;
            }
        }
    }

    #[test]
    fn a_new_question_is_put_off_for_a_quarter_and_for_a_dial_at_most_half_an_hour() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let day = minutes(24 * 60);
        for (who, out, span, after) in [
            (Who::Other, 0, Duration::ZERO, JOINED),
            (Who::Other, 9, minutes(20), minutes(5)),
            (Who::Other, 30, day, minutes(6 * 60)),
            (Who::Dial, 31, minutes(20), JOINED),
            (Who::Dial, 32, minutes(8), minutes(2)),
            (Who::Dial, 95, day, minutes(5)),
            (Who::Dial, 96, minutes(60), minutes(15)),
            (Who::Dial, 255, day, minutes(30)),
            (Who::Dial, 256, day, minutes(6 * 60)),
        ] {
            assert_eq!(fresh_after(who, out, span), after, "{out} out, {span:?}");
        }
    }

    #[test]
    fn hostport_brackets_a_v6_literal() {
        assert_eq!(hostport("roomler.ai", 443), "roomler.ai:443");
        assert_eq!(hostport("2001:db8::1", 3478), "[2001:db8::1]:3478");
        assert_eq!(hostport("[2001:db8::1]", 3478), "[2001:db8::1]:3478");
    }
}
