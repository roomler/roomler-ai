// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5363 — Linux: the DNS settings of our own link in systemd-resolved, and what
//! happens when they are gone.
//!
//! systemd-resolved keeps a DNS server and some domains for each link, and anybody
//! with root can change them. They were written once, so what another program took
//! away stayed away until the daemon's next start, while the status went on saying
//! that they stand.
//!
//! **One place.** [`Asked`] is what the daemon wants on a link now: the zone's part
//! and the exit's. Every change of ours goes through its lock, and so does what is
//! written again, which is always what is wanted at that moment. A part that is let
//! go is out of it before its settings are taken off the link, so nothing brings
//! back what was taken out on purpose.
//!
//! **The look.** A thread for each link, away from the runtime, compares every 5 s
//! the file in which systemd-resolved keeps the link's settings with its bytes of
//! the last look. The file is private data, so its text is never read for a meaning:
//! only when it is another one does `resolvectl` say what stands. Ours stands when
//! our server and all our domains are among it. What somebody added is left alone.
//!
//! **The limit** ([`Pace`]). Nothing here tells another program from a person, so a
//! loss is written again whoever caused it: five times within about a minute, then
//! once an hour for a day, then not any more. Once the settings have stood for an
//! hour all of that is there again. `ROOMLERD_DNS_LINK_KEEP=0`: looked at, and never
//! written again.
//!
//! **A stop of systemd-resolved is no loss.** Nothing asks it while it is away, and
//! once it is back it is told once, if it did not keep the settings itself.
//!
//! **Never** another link, a link that took our name, the global settings, or
//! anything once the daemon has begun to stop.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use super::PurgeGate;
use crate::overlay::ROUTE_GUARD_LOG;
use crate::start::Step;

#[cfg(test)]
mod resolved_tests;
#[cfg(test)]
mod tests;

/// Where systemd-resolved keeps each link's settings, one file an interface index.
const SETTINGS: &str = "/run/systemd/resolve/netif";
/// Its own socket. Asked only where systemd does not run it: since systemd 258 the
/// socket is systemd's, and a connection to it starts a stopped systemd-resolved.
const SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve";
/// Where systemd runs this host's services, and the kernel's list of the processes of
/// this one: below one of these, by the version of the cgroups.
const SYSTEMD: &str = "/run/systemd/system";
const CGROUPS: [&str; 3] = [
    "/sys/fs/cgroup",
    "/sys/fs/cgroup/unified",
    "/sys/fs/cgroup/systemd",
];
const SERVICE: &str = "system.slice/systemd-resolved.service/cgroup.procs";
/// A `resolvectl` takes some milliseconds. One that hangs is ended.
const PROGRAM: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct Times {
    /// From one look at the file to the next.
    look: Duration,
    /// From a loss, and from a write, to the next step: another program may not
    /// have finished.
    settle: Duration,
    /// Between the first two writes of a loss; doubled for each one after them.
    gap: Duration,
    /// Between two writes once the first ones are used up, and how long the settings
    /// have to stand until all of them are there again.
    rest: Duration,
    /// Between two looks with `resolvectl` where the file tells nothing.
    blind: Duration,
}

const TIMES: Times = Times {
    look: Duration::from_secs(5),
    settle: Duration::from_secs(2),
    gap: Duration::from_secs(4),
    rest: Duration::from_secs(3600),
    blind: Duration::from_secs(60),
};
/// How often a loss is written again at first, and then once a [`Times::rest`].
const TRIES: u32 = 5;
const RESTS: u32 = 24;

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The settings of one link.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Want {
    server: Ipv4Addr,
    /// As `resolvectl` takes them: `~<zone>`, and `~.` for every name.
    domains: Vec<String>,
    /// The zone that our own resolver at `server` answers. `None`: a public server.
    zone: Option<String>,
}

impl Want {
    fn new(server: Ipv4Addr, zone: Option<&str>, all: bool) -> Self {
        let zones = zone.map(|z| format!("~{z}"));
        Self {
            server,
            domains: zones.into_iter().chain(all.then(|| "~.".into())).collect(),
            zone: zone.map(str::to_string),
        }
    }

    /// The two programs that write it. Each replaces what the link had of its kind.
    /// The server first: names are sent to a link only with a server that is ours.
    fn programs(&self, link: &str) -> [Vec<String>; 2] {
        let mut dns = resolvectl("dns", link);
        dns.push(self.server.to_string());
        let mut domain = resolvectl("domain", link);
        domain.extend(self.domains.iter().cloned());
        [dns, domain]
    }

    fn stands_in(&self, servers: &[String], domains: &[String]) -> bool {
        let server = self.server.to_string();
        let has = |d: &String| domains.iter().any(|there| there.eq_ignore_ascii_case(d));
        servers.contains(&server) && self.domains.iter().all(has)
    }
}

fn resolvectl(verb: &str, link: &str) -> Vec<String> {
    ["resolvectl", verb, link].map(str::to_string).to_vec()
}

/// A program that runs, by its number and when it began, for a number is used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: i32,
    began: u64,
}

impl Process {
    fn of(pid: i32) -> Option<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Its own name can hold anything, so what is counted begins behind it.
        let (_, fields) = stat.rsplit_once(") ")?;
        let began = fields.split(' ').nth(19)?.parse().ok()?;
        Some(Self { pid, began })
    }
}

/// Whether systemd-resolved runs. Asking it over the bus would start a stopped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolved {
    Runs(Process),
    /// Not where it is looked for. Before it was ever seen that tells nothing.
    NotSeen,
}

/// What this module needs of the system. A unit test has one of its own.
trait Host: Sync {
    fn now(&self) -> Instant;
    /// The index of the interface with this name.
    fn index(&self, link: &str) -> Option<u32>;
    /// The link's file, or `None`: nothing is set there, or it cannot be read.
    fn settings(&self, index: u32) -> Option<Vec<u8>>;
    /// `known` is the one that ran at the last look.
    fn resolved(&self, known: Option<Process>) -> Resolved;
    /// `resolvectl dns <index>` or `domain <index>`: what is listed for the link.
    fn listed(&self, verb: &str, index: u32) -> Option<Vec<String>>;
    /// A change of ours, as every DNS change is made ([`super::run_blocking`]).
    fn change(&self, args: Vec<String>, gate: &'static PurgeGate) -> Step;
    /// Everything of the link's is taken off as its zone ends.
    fn revert(&self, link: &str);
    /// One program of a write that nobody waits for: whether it did its work, or
    /// `None` when it gave way.
    fn again(&self, args: &[String], gives_way: &dyn Fn() -> bool) -> Option<bool>;
    /// Whether our own resolver answers there now.
    fn answers(&self, want: &Want) -> bool;
    /// `ROOMLERD_DNS_LINK_KEEP`.
    fn keeps(&self) -> bool;
}

struct Os;

impl Host for Os {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn index(&self, link: &str) -> Option<u32> {
        let name = std::ffi::CString::new(link).ok()?;
        // SAFETY: a NUL-terminated name that outlives the call.
        match unsafe { libc::if_nametoindex(name.as_ptr()) } {
            0 => None,
            index => Some(index),
        }
    }

    fn settings(&self, index: u32) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        let file = std::fs::File::open(format!("{SETTINGS}/{index}")).ok()?;
        file.take(64 * 1024).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    fn resolved(&self, known: Option<Process>) -> Resolved {
        if let Some(known) = known.filter(|known| Process::of(known.pid) == Some(*known)) {
            return Resolved::Runs(known);
        }
        let runs = if std::path::Path::new(SYSTEMD).exists() {
            CGROUPS.iter().find_map(|root| {
                let its = std::fs::read_to_string(format!("{root}/{SERVICE}")).ok()?;
                its.lines().find_map(|pid| Process::of(pid.parse().ok()?))
            })
        } else {
            // Another namespace's has no number here. It is asked each time.
            UnixStream::connect(SOCKET)
                .ok()
                .map(|there| Process::of(peer_of(&there)).unwrap_or(Process { pid: 0, began: 0 }))
        };
        runs.map_or(Resolved::NotSeen, Resolved::Runs)
    }

    fn listed(&self, verb: &str, index: u32) -> Option<Vec<String>> {
        let mut program = crate::start::system_command("resolvectl");
        program
            .args([verb, &index.to_string()])
            .env("LC_ALL", "C")
            .env("SYSTEMD_COLORS", "0");
        let out = crate::child::output_bounded(&mut program, PROGRAM).ok()?;
        let said = String::from_utf8_lossy(&out.stdout);
        out.status.success().then(|| words_after(&said)).flatten()
    }

    fn change(&self, args: Vec<String>, gate: &'static PurgeGate) -> Step {
        super::run_blocking(args, gate)
    }

    fn revert(&self, link: &str) {
        let mut revert = crate::start::system_command("resolvectl");
        let _ = crate::start::output_kept(revert.args(["revert", link]));
    }

    fn again(&self, args: &[String], gives_way: &dyn Fn() -> bool) -> Option<bool> {
        if gives_way() {
            return None;
        }
        let mut program = crate::start::system_command(&args[0]);
        let Ok(mut child) = super::unread(program.args(&args[1..])).spawn() else {
            return Some(false);
        };
        let until = Instant::now() + PROGRAM;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status.success()),
                Ok(None) if !gives_way() && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (!gives_way()).then_some(false);
                }
            }
        }
    }

    fn answers(&self, want: &Want) -> bool {
        let Some(zone) = &want.zone else { return true };
        let asked = || -> std::io::Result<bool> {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            socket.connect((want.server, 53))?;
            socket.set_read_timeout(Some(Duration::from_secs(1)))?;
            let mut query = vec![0x53, 0x63, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            for label in super::PROBE_LABEL.split('.').chain(zone.split('.')) {
                query.push(label.len() as u8);
                query.extend(label.as_bytes());
            }
            query.extend([0, 0, 1, 0, 1]);
            socket.send(&query)?;
            let mut said = [0u8; 512];
            let got = socket.recv(&mut said)?;
            Ok(got >= 12 && said[..2] == query[..2])
        };
        asked().unwrap_or(false)
    }

    fn keeps(&self) -> bool {
        crate::env::flag("DNS_LINK_KEEP", true)
    }
}

/// Who listens at the other end, by the kernel's word. 0: nobody we can name.
fn peer_of(there: &UnixStream) -> i32 {
    // SAFETY: an all-zero `ucred` is a valid value of a plain C struct.
    let mut who: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: an open socket, and a buffer of the size that is named.
    let got = unsafe {
        libc::getsockopt(
            there.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut who).cast(),
            &mut size,
        )
    };
    if got == 0 { who.pid } else { 0 }
}

/// The words of `Link 5 (roomler0): 100.64.0.9`, also where they take more lines.
fn words_after(said: &str) -> Option<Vec<String>> {
    let (_, words) = said.split_once("):")?;
    Some(words.split_whitespace().map(str::to_string).collect())
}

/// What the parts of a link want, by who asked for it.
#[derive(Clone, Default)]
struct Parts {
    /// The MagicDNS zone's, with the number of the change that made it.
    zone: Option<(u64, Want)>,
    /// The exit's, which holds the zone's too. It is wanted for as long as the
    /// runtime that asked for it is there.
    exit: Option<(Weak<()>, Want)>,
}

impl Parts {
    fn want(&self) -> Option<&Want> {
        let exit = self
            .exit
            .as_ref()
            .filter(|(runtime, _)| runtime.strong_count() > 0);
        exit.map(|(_, want)| want)
            .or(self.zone.as_ref().map(|(_, want)| want))
    }
}

/// What the daemon wants on a link now. Held while a program of ours changes it.
#[derive(Default)]
struct Asked {
    parts: Parts,
    /// The interface our last change went to. Another index under the same name is
    /// somebody else's link until we write to it ourselves.
    index: Option<u32>,
    /// One more with each change of ours.
    turn: u64,
    /// Nothing is wanted any more, and the link has left [`Links::held`].
    ended: bool,
    watched: bool,
}

/// What stands on a link, as last looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Standing {
    Ours = 0,
    TakenAway,
    /// The first writes of the limit are used up, or all of them.
    OnceAnHour,
    GivenUp,
    /// `ROOMLERD_DNS_LINK_KEEP=0`.
    LeftAway,
    NobodyThere,
    /// The interface is gone, or it is not the one we wrote to.
    NoLink,
}

impl Standing {
    fn of(number: u8) -> Self {
        [
            Self::Ours,
            Self::TakenAway,
            Self::OnceAnHour,
            Self::GivenUp,
            Self::LeftAway,
            Self::NobodyThere,
            Self::NoLink,
        ][usize::from(number)]
    }

    /// Why the host's names do not reach us, for the status.
    fn words(self) -> Option<&'static str> {
        Some(match self {
            Self::Ours => return None,
            Self::TakenAway => {
                "another program, or a person, took the DNS settings off the overlay's interface; \
                 they are written again within seconds"
            }
            Self::OnceAnHour => {
                "another program takes the DNS settings off the overlay's interface each time they \
                 are written; the next try is within the hour"
            }
            Self::GivenUp => {
                "another program takes the DNS settings off the overlay's interface each time they \
                 are written; they stay away until the daemon starts again"
            }
            Self::LeftAway => {
                "another program, or a person, took the DNS settings off the overlay's interface, \
                 and ROOMLERD_DNS_LINK_KEEP=0 leaves them away"
            }
            Self::NobodyThere => "systemd-resolved does not answer",
            Self::NoLink => "the overlay's interface is not there",
        })
    }
}

struct Link {
    name: String,
    home: &'static Links,
    asked: Mutex<Asked>,
    /// A change of ours, for the thread that looks.
    changed: Condvar,
    /// Changes of ours that ask for the lock: a write that is under way gives way.
    waiting: AtomicU32,
    /// [`Standing`], and how often it changed. Read without the lock.
    standing: AtomicU8,
    moves: AtomicU32,
    /// What ours stood in at the last look.
    seen: Mutex<Option<Seen>>,
}

/// Where ours stood, to tell without a program whether anything has changed since.
#[derive(Clone)]
struct Seen {
    index: u32,
    resolved: Process,
    settings: Option<Vec<u8>>,
}

impl Seen {
    fn still(&self, host: &dyn Host, link: &str) -> bool {
        host.index(link) == Some(self.index)
            && host.resolved(Some(self.resolved)) == Resolved::Runs(self.resolved)
            && host.settings(self.index) == self.settings
    }
}

/// The links something is wanted on.
struct Links {
    /// Asked for behind a link's own lock, never ahead of it.
    held: Mutex<BTreeMap<String, Arc<Link>>>,
    /// The daemon ends: nothing is written from here on, only taken off.
    stopping: AtomicBool,
    host: &'static dyn Host,
    times: Times,
    /// Whether a thread looks after them.
    looks: bool,
}

static OF_THIS_HOST: Links = Links::new(&Os, TIMES, true);

/// This process's links, or a test's own.
fn here() -> &'static Links {
    #[cfg(test)]
    if let Some(theirs) = tests::theirs() {
        return theirs;
    }
    &OF_THIS_HOST
}

/// The part of the settings a change is about.
enum Part {
    Zone(Want),
    Exit(Weak<()>, Want),
}

impl Links {
    const fn new(host: &'static dyn Host, times: Times, looks: bool) -> Self {
        Self {
            held: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            host,
            times,
            looks,
        }
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// The link of this name, made when nothing was wanted on it.
    fn entry(&'static self, name: &str) -> Arc<Link> {
        let mut held = lock(&self.held);
        let link = held.entry(name.to_string()).or_insert_with(|| {
            Arc::new(Link {
                name: name.to_string(),
                home: self,
                asked: Mutex::default(),
                changed: Condvar::new(),
                waiting: AtomicU32::new(0),
                standing: AtomicU8::new(Standing::Ours as u8),
                moves: AtomicU32::new(0),
                seen: Mutex::default(),
            })
        });
        Arc::clone(link)
    }

    /// Writes what is wanted once `part` is, and keeps it. Where a program fails the
    /// part is not wanted, and what was before it still is.
    fn write(
        &'static self,
        gate: &'static PurgeGate,
        name: &str,
        part: Part,
    ) -> (Step, Arc<Link>, u64) {
        loop {
            let link = self.entry(name);
            let mut asked = link.change();
            if asked.ended {
                continue; // let go between the two locks: a new entry
            }
            let turn = asked.turn + 1;
            let mut next = asked.parts.clone();
            match part {
                Part::Zone(ref want) => next.zone = Some((turn, want.clone())),
                Part::Exit(ref runtime, ref want) => {
                    next.exit = Some((runtime.clone(), want.clone()));
                }
            }
            let step = match next.want() {
                Some(want) if !self.stopping() => link.set(want, &mut asked.index, gate),
                _ => Step::Refused,
            };
            if step == Step::Done {
                asked.parts = next;
            }
            link.turned(&mut asked, !step.is_due());
            drop(asked);
            return (step, link, turn);
        }
    }

    /// The exit's part is let go: the zone's stays, or nothing of ours.
    fn unsteer(&'static self, gate: &'static PurgeGate, name: &str) -> Step {
        let revert = || self.host.change(resolvectl("revert", name), gate);
        loop {
            let held = lock(&self.held).get(name).cloned();
            let Some(link) = held else { return revert() };
            let mut asked = link.change();
            if asked.ended {
                continue;
            }
            // Out of what is wanted first: whatever becomes of the program below, it
            // is not written again.
            asked.parts.exit = None;
            let step = if self.host.index(name) != asked.index {
                Step::Done // our interface took its settings with it
            } else {
                match asked.parts.want().cloned() {
                    Some(want) if !self.stopping() => link.set(&want, &mut asked.index, gate),
                    _ => revert(),
                }
            };
            link.turned(&mut asked, true);
            return step;
        }
    }

    /// Why what is wanted on this link is not in effect now. `None`: it stood at the
    /// last look and nothing has changed since, or nothing looks.
    fn lost(&self, name: &str) -> Option<&'static str> {
        let link = lock(&self.held).get(name).cloned()?;
        link.standing().words().or_else(|| {
            let seen = lock(&link.seen).clone()?;
            (!seen.still(self.host, name)).then_some(
                "something changed the DNS settings of the overlay's interface a moment ago; \
                 they are looked at within seconds",
            )
        })
    }

    fn stop(&self, wait: Duration) {
        self.stopping.store(true, Ordering::SeqCst);
        let until = Instant::now() + wait;
        let held: Vec<Arc<Link>> = lock(&self.held).values().cloned().collect();
        for link in held {
            while matches!(link.asked.try_lock(), Err(TryLockError::WouldBlock))
                && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

impl Link {
    fn now(&self, standing: Standing) {
        if standing != Standing::Ours {
            *lock(&self.seen) = None;
        }
        if self.standing.swap(standing as u8, Ordering::SeqCst) != standing as u8 {
            self.moves.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn standing(&self) -> Standing {
        Standing::of(self.standing.load(Ordering::SeqCst))
    }

    /// The lock, for a change of ours: what the thread writes just then gives way.
    fn change(&self) -> MutexGuard<'_, Asked> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let asked = lock(&self.asked);
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        asked
    }

    /// Under the lock: a change of ours writes `want`, by the link's name. `index` is
    /// then the interface that has it.
    fn set(&self, want: &Want, index: &mut Option<u32>, gate: &'static PurgeGate) -> Step {
        let host = self.home.host;
        let before = host.index(&self.name);
        *lock(&self.seen) = None;
        for program in want.programs(&self.name) {
            match host.change(program, gate) {
                Step::Done => {}
                not => return not,
            }
        }
        // Another one has taken the name meanwhile: which of them was written to?
        if host.index(&self.name) != before {
            return Step::Refused;
        }
        *index = before;
        self.now(Standing::Ours);
        Step::Done
    }

    /// Under the lock, behind each change of ours: the thread looks at once, and it is
    /// started or let go. `happened`: not where no program of it was started.
    fn turned(self: &Arc<Self>, asked: &mut Asked, happened: bool) {
        asked.turn += u64::from(happened);
        self.changed.notify_all();
        if asked.parts.want().is_none() {
            self.end(asked);
        } else if self.home.looks && !asked.watched {
            let link = Arc::clone(self);
            let thread = std::thread::Builder::new().name("dns-link".into());
            match thread.spawn(move || link.keep()) {
                Ok(_) => asked.watched = true,
                Err(e) => debug!(%e, "magicdns: nothing looks after the link's DNS settings"),
            }
        }
    }

    /// Under the lock: nothing is wanted on it any more.
    fn end(self: &Arc<Self>, asked: &mut Asked) {
        asked.ended = true;
        let mut held = lock(&self.home.held);
        if held.get(&self.name).is_some_and(|it| Arc::ptr_eq(it, self)) {
            held.remove(&self.name);
        }
    }

    /// The thread's life: a look, a wait, until nothing is wanted.
    fn keep(self: Arc<Self>) {
        let mut eye = Eye::default();
        let mut wait = Duration::ZERO;
        while let Some(next) = self.step(&mut eye, wait) {
            wait = next;
        }
    }

    /// Waits, no longer than until the next change of ours, and looks. Returns the
    /// next wait, or `None` when nothing is wanted any more.
    fn step(self: &Arc<Self>, eye: &mut Eye, wait: Duration) -> Option<Duration> {
        let still = |asked: &mut Asked| !asked.ended && asked.turn == eye.turn;
        let (mut asked, _) = self
            .changed
            .wait_timeout_while(lock(&self.asked), wait, still)
            .unwrap_or_else(PoisonError::into_inner);
        if asked.ended || self.home.stopping() {
            return None;
        }
        let Some(want) = asked.parts.want().cloned() else {
            // The runtime of the exit's part is gone, and nothing else is wanted.
            self.end(&mut asked);
            return None;
        };
        let (turn, index) = (asked.turn, asked.index);
        drop(asked);
        Some(eye.look(self, &want, turn, index))
    }

    /// Writes what is wanted now, if that is still the change numbered `turn`. `None`:
    /// it is not, the link is not ours any more, or a change of ours came meanwhile.
    fn write_again(&self, turn: u64) -> Option<bool> {
        let host = self.home.host;
        let asked = lock(&self.asked);
        let index = asked.index?;
        if asked.ended || asked.turn != turn || host.index(&self.name) != Some(index) {
            return None;
        }
        let gives_way = || self.home.stopping() || self.waiting.load(Ordering::SeqCst) > 0;
        // By its number: the name can be another one's once the program looks it up.
        for program in asked.parts.want()?.programs(&index.to_string()) {
            if !host.again(&program, &gives_way)? {
                return Some(false);
            }
        }
        Some(true)
    }
}

/// What a look with `resolvectl` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Saw {
    Ours,
    /// How many servers and domains stand there instead.
    Others(usize, usize),
    Nobody,
}

/// How often a loss is written again.
#[derive(Default)]
struct Pace {
    tries: u32,
    last: Option<Instant>,
    stands_since: Option<Instant>,
    said: Option<Standing>,
}

impl Pace {
    /// How long until the next write may come. `None`: none comes any more.
    fn wait(&self, now: Instant, times: &Times) -> Option<Duration> {
        let after = match self.tries {
            0 => return Some(Duration::ZERO),
            tries if tries < TRIES => times.gap * (1 << (tries - 1)),
            tries if tries < TRIES + RESTS => times.rest,
            _ => return None,
        };
        let since = self.last.map_or(after, |last| now - last);
        Some(after.saturating_sub(since))
    }

    fn tried(&mut self, now: Instant) {
        self.tries += 1;
        self.last = Some(now);
    }

    fn lost(&mut self) {
        self.stands_since = None;
    }

    /// The settings stand. Returns whether they have stood long enough just now that
    /// a limit that had been reached is whole again.
    fn stands(&mut self, now: Instant, times: &Times) -> bool {
        let since = *self.stands_since.get_or_insert(now);
        if now - since < times.rest {
            return false;
        }
        let reached = [Some(Standing::OnceAnHour), Some(Standing::GivenUp)];
        reached.contains(&std::mem::take(self).said)
    }
}

/// What the thread of a link knows between two looks.
#[derive(Default)]
struct Eye {
    turn: u64,
    /// The link's file at the last look, and whether there was a look.
    settings: Option<Option<Vec<u8>>>,
    resolved: Option<Process>,
    asked_at: Option<Instant>,
    saw: Option<Saw>,
    /// Since when something else stands there.
    lost: Option<Instant>,
    /// systemd-resolved was away, and has not been seen with our settings since.
    is_back: bool,
    pace: Pace,
}

impl Eye {
    /// One look, and a write when one is due. Returns the wait until the next.
    fn look(&mut self, link: &Link, want: &Want, turn: u64, index: Option<u32>) -> Duration {
        let (host, times) = (link.home.host, &link.home.times);
        let now = host.now();
        if turn != self.turn {
            // A change of ours: what was seen before it says nothing any more.
            self.turn = turn;
            self.settings = None;
            self.lost = None;
        }
        let Some(index) = index.filter(|index| host.index(&link.name) == Some(*index)) else {
            self.settings = None;
            link.now(Standing::NoLink);
            return times.look;
        };
        match host.resolved(self.resolved) {
            Resolved::Runs(it) => {
                if self.resolved.is_some_and(|before| before != it) {
                    self.is_back = true;
                    self.settings = None;
                }
                self.resolved = Some(it);
            }
            Resolved::NotSeen if self.resolved.is_none() => {
                debug!(link = %link.name, "magicdns: whether systemd-resolved runs is not to be seen here, so nothing looks after the link's DNS settings (#5363)");
                return times.blind;
            }
            Resolved::NotSeen => {
                self.is_back = true;
                self.settings = None;
                self.lost = None;
                self.pace.lost();
                link.now(Standing::NobodyThere);
                return times.look;
            }
        }
        // The file is read first, so a change behind it is seen by the next look.
        let settings = host.settings(index);
        let blind = settings.is_none() && self.saw == Some(Saw::Ours);
        let blind = blind && self.asked_at.is_none_or(|at| now - at >= times.blind);
        let mut fresh = false;
        if self.settings.as_ref() != Some(&settings) || self.saw == Some(Saw::Nobody) || blind {
            self.ask(host, want, index, now);
            if let (Some(Saw::Ours), Some(resolved)) = (self.saw, self.resolved) {
                *lock(&link.seen) = Some(Seen {
                    index,
                    resolved,
                    settings: settings.clone(),
                });
            }
            self.settings = Some(settings);
            fresh = true;
        }
        match self.saw {
            Some(Saw::Ours) => {
                self.lost = None;
                self.is_back = false;
                link.now(Standing::Ours);
                if self.pace.stands(now, times) {
                    info!(
                        target: ROUTE_GUARD_LOG,
                        link = %link.name,
                        "magicdns: the link's DNS settings have stood for an hour; a loss is \
                         written again at once from here on (#5363)"
                    );
                }
                times.look
            }
            Some(Saw::Others(servers, domains)) => {
                self.pace.lost();
                if !host.keeps() {
                    self.say(link, Standing::LeftAway, servers, domains);
                    return times.look;
                }
                let lost = now - *self.lost.get_or_insert(now);
                if lost < times.settle {
                    link.now(Standing::TakenAway);
                    return times.settle.saturating_sub(lost);
                }
                let wait = if self.is_back {
                    Some(Duration::ZERO)
                } else {
                    self.pace.wait(now, times)
                };
                match wait {
                    Some(wait) if wait.is_zero() && fresh => self.write(link, want, turn, now),
                    // What stands now is what counts, not what stood at an earlier look.
                    Some(wait) if wait.is_zero() => {
                        self.settings = None;
                        wait
                    }
                    Some(wait) => {
                        if self.pace.tries >= TRIES {
                            self.say(link, Standing::OnceAnHour, servers, domains);
                        } else {
                            link.now(Standing::TakenAway);
                        }
                        wait.min(times.look)
                    }
                    None => {
                        self.say(link, Standing::GivenUp, servers, domains);
                        times.look
                    }
                }
            }
            _ => {
                self.lost = None;
                self.pace.lost();
                // It answers for no interface that has gone since.
                let there = host.index(&link.name) == Some(index);
                link.now(if there {
                    Standing::NobodyThere
                } else {
                    Standing::NoLink
                });
                times.look
            }
        }
    }

    fn ask(&mut self, host: &dyn Host, want: &Want, index: u32, now: Instant) {
        let listed = |verb| host.listed(verb, index);
        self.asked_at = Some(now);
        self.saw = Some(match listed("dns").zip(listed("domain")) {
            Some((servers, domains)) if want.stands_in(&servers, &domains) => Saw::Ours,
            Some((servers, domains)) => Saw::Others(servers.len(), domains.len()),
            None => Saw::Nobody,
        });
    }

    fn write(&mut self, link: &Link, want: &Want, turn: u64, now: Instant) -> Duration {
        let (host, times) = (link.home.host, &link.home.times);
        self.settings = None;
        // The OS is never pointed at a resolver of ours that does not answer: with an
        // exit in use that is every name of the host.
        if !host.answers(want) {
            debug!(link = %link.name, "magicdns: the link's DNS settings are gone, and our resolver does not answer; not written (#5363)");
            return times.look;
        }
        let Some(done) = link.write_again(turn) else {
            return Duration::ZERO;
        };
        self.lost = None;
        // The one write that systemd-resolved gets once it is back is no try.
        if !std::mem::take(&mut self.is_back) {
            self.pace.tried(now);
        }
        info!(
            target: ROUTE_GUARD_LOG,
            link = %link.name, done, tries = self.pace.tries,
            "magicdns: the link's DNS settings were gone, taken away by another program or by \
             hand; written again (#5363)"
        );
        times.settle
    }

    /// The settings stay away, for an hour or for good: said once, with what stands
    /// there by number alone.
    fn say(&mut self, link: &Link, standing: Standing, servers: usize, domains: usize) {
        link.now(standing);
        if self.pace.said.replace(standing) == Some(standing) {
            return;
        }
        let what = match standing {
            Standing::OnceAnHour => "written again once an hour from here on",
            Standing::GivenUp => "not written again until the daemon starts again",
            _ => "ROOMLERD_DNS_LINK_KEEP=0 leaves them away",
        };
        warn!(
            link = %link.name, tries = self.pace.tries, servers, domains,
            "magicdns: the link's DNS settings are gone, taken away by another program or by \
             hand; {what} (#5363)"
        );
    }
}

/// The zone's part of a link, for as long as it is wanted. [`Drop`] lets it go.
pub(super) struct Zone {
    link: Arc<Link>,
    turn: u64,
    /// The moves the holder has heard of.
    heard: AtomicU32,
}

impl Zone {
    /// Whether what stands there changed since the last call, as last looked at.
    pub(super) fn moved(&self) -> bool {
        let moves = self.link.moves.load(Ordering::SeqCst);
        self.heard.swap(moves, Ordering::SeqCst) != moves
    }
}

impl Drop for Zone {
    /// Takes everything of ours off the link, the exit's part with it. Not where a
    /// newer runtime has written there, and not off somebody else's link that took
    /// our name.
    fn drop(&mut self) {
        let mut asked = self.link.change();
        let zone = asked.parts.zone.as_ref();
        if zone.is_none_or(|(turn, _)| *turn != self.turn) {
            return;
        }
        asked.parts = Parts::default();
        let host = self.link.home.host;
        if host.index(&self.link.name) == asked.index {
            host.revert(&self.link.name);
        }
        self.link.turned(&mut asked, true);
    }
}

/// Off the reactor: `work` runs programs, and it may wait for one of the thread's.
/// `None` where it did not come to its end.
async fn off_the_loop<T: Send + 'static>(
    work: impl FnOnce(&'static Links, &'static PurgeGate) -> T + Send + 'static,
) -> Option<T> {
    let (links, gate) = (here(), super::purges());
    crate::start::blocking(move || work(links, gate)).await.ok()
}

/// Points `link` at our resolver for `domain`, beside what an exit wants there.
pub(super) async fn steer_zone(
    link: &str,
    resolver: Ipv4Addr,
    domain: &str,
) -> (Step, Option<Zone>) {
    let (link, want) = (link.to_string(), Want::new(resolver, Some(domain), false));
    let made = off_the_loop(move |links, gate| {
        let (step, link, turn) = links.write(gate, &link, Part::Zone(want));
        let zone = (step == Step::Done).then(|| Zone {
            heard: AtomicU32::new(link.moves.load(Ordering::SeqCst)),
            link,
            turn,
        });
        (step, zone)
    });
    made.await.unwrap_or((Step::Refused, None))
}

/// Every name goes to `target`, and `domain`'s with them, for as long as `runtime` is
/// there and until [`unsteer_all`].
pub(super) async fn steer_all(
    link: &str,
    target: Ipv4Addr,
    domain: Option<&str>,
    runtime: &Arc<()>,
) -> Step {
    let (link, want) = (link.to_string(), Want::new(target, domain, true));
    let part = Part::Exit(Arc::downgrade(runtime), want);
    let made = off_the_loop(move |links, gate| links.write(gate, &link, part).0);
    made.await.unwrap_or(Step::Refused)
}

/// The exit's part is taken out.
pub(super) async fn unsteer_all(link: &str) -> Step {
    let link = link.to_string();
    let made = off_the_loop(move |links, gate| links.unsteer(gate, &link));
    made.await.unwrap_or(Step::Refused)
}

/// Why what is wanted on `link` is not in effect now ([`Links::lost`]).
pub(super) fn lost(link: &str) -> Option<&'static str> {
    here().lost(link)
}

/// The daemon ends, and nothing is written from here on. A write that is under way
/// gives way, and is waited for up to `wait`: what takes the settings off comes
/// behind it.
pub(super) fn stop(wait: Duration) {
    here().stop(wait);
}
