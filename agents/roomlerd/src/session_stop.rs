// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5457 — a stop of the daemon ends what its open SSH sessions run, on Linux and
//! macOS (`docs/roomler-ssh.md`, What outlives a session).
//!
//! On Windows a session is in a job, which the kernel closes as the daemon goes. A
//! process group has no such end: somebody has to signal it. Under a systemd unit of
//! ours systemd does, with the unit's own time (90 s), and this module stays out of its
//! way. Everywhere else the daemon does it here, before it leaves.
//!
//! - Every open session is in one register, by what holds its programs: a command's
//!   process group, a terminal's session id ([`Held`]).
//! - [`begin`] asks all of them to end, at once, and kills [`GRACE`] later what is left.
//!   Every deliberate end says it first: `note_stopping`, which each arm of the run
//!   loop begins with, and the ends that have no stop (`run_end`).
//! - [`finish`] waits for that, before the runtime goes (`runtime_exit::shut_down`) or
//!   the process does.
//!
//! A crash passes neither: the watchdog's exits, a panic, a kill from outside.
//!
//! ⚠️ **An entry leaves the register before its leader is collected.** An uncollected
//! process keeps its pid, and with it the id of its group and of its session, so no
//! signal here reaches a group that the kernel gave to somebody else since. Every
//! signal goes out under the register's lock, and [`Open::leave`] waits while a stop
//! runs. Each one asks the kernel first whether that still holds ([`Held::is_ours`]).
//!
//! What a Fleet RPC command runs is never in it: such a command may be what stops,
//! updates or repairs this daemon, with nobody at the device
//! (`docs/roomler-ssh.md`).

use std::collections::BTreeMap;
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use libc::pid_t;
use tokio_util::sync::CancellationToken;

/// How long the programs have to end by themselves, all sessions together, from the
/// start of the stop. The rest of the stop runs meanwhile. launchd kills a job 5 s
/// after it asked it to stop (macOS 15), and the runtime has 3 s of them.
pub const GRACE: Duration = Duration::from_secs(1);

/// How long [`finish`] waits for a killed program to be gone.
pub const KILLED_WITHIN: Duration = Duration::from_millis(250);

/// How often the stop looks whether anything is left.
const LOOK_EVERY: Duration = Duration::from_millis(25);

/// What holds a session's programs, by the pid of the process that leads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// A command: its process group.
    Group(pid_t),
    /// A terminal: every process of its session, for a shell gives each job a group of
    /// its own.
    #[cfg(feature = "ssh-server")]
    Session(pid_t),
}

impl Held {
    /// The process that leads it.
    fn leader(self) -> pid_t {
        match self {
            Self::Group(leader) => leader,
            #[cfg(feature = "ssh-server")]
            Self::Session(leader) => leader,
        }
    }

    /// Whether its leader is a child of ours that nobody has collected, ended or not. Its
    /// pid is nobody else's for so long, nor is the id of its group or of its session.
    ///
    /// Any doubt is a no: nothing is signalled then, and [`runs`](Self::runs) reads as
    /// nothing left, so no stop waits for what it may not end.
    fn is_ours(self) -> bool {
        self.leader() > 1 && is_uncollected(self.leader())
    }

    /// The polite signals. A command is told as systemd tells it. A terminal is hung up
    /// too, as it is when its window closes: a shell at a prompt hears nothing else. One
    /// that is stopped has to go on to hear them.
    fn ask(self) {
        self.signal(libc::SIGTERM);
        #[cfg(feature = "ssh-server")]
        if matches!(self, Self::Session(_)) {
            self.signal(libc::SIGHUP);
        }
        self.signal(libc::SIGCONT);
    }

    /// To an id that is not ours any more it sends nothing.
    fn signal(self, signal: libc::c_int) {
        if !self.is_ours() {
            return;
        }
        match self {
            Self::Group(leader) => {
                // SAFETY: `killpg(2)` on a group whose leader is not collected.
                unsafe { libc::killpg(leader, signal) };
            }
            #[cfg(feature = "ssh-server")]
            Self::Session(leader) => {
                crate::pty::signal_session(leader, signal);
            }
        }
    }

    /// Whether a process of it still runs. Its leader may have ended and wait to be
    /// collected, which is none.
    fn runs(self) -> bool {
        let of_it = |pid: &pid_t| match self {
            // SAFETY: it only reads.
            Self::Group(leader) => unsafe { libc::getpgid(*pid) == leader },
            #[cfg(feature = "ssh-server")]
            // SAFETY: it only reads.
            Self::Session(leader) => unsafe { libc::getsid(*pid) == leader },
        };
        self.is_ours() && pids().into_iter().filter(of_it).any(runs)
    }
}

/// Every process of this system that this one may see.
#[cfg(target_os = "linux")]
pub(crate) fn pids() -> Vec<pid_t> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

/// Every process of this system that this one may see.
#[cfg(target_os = "macos")]
pub(crate) fn pids() -> Vec<pid_t> {
    // SAFETY: with no buffer it only answers how many there are.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Room for those that start before the second call.
    let mut pids: Vec<pid_t> = vec![0; count.max(0) as usize + 256];
    let bytes = std::mem::size_of_val(&pids[..]) as libc::c_int;
    // SAFETY: `pids` is valid for `bytes` bytes of writes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(count.max(0) as usize);
    pids
}

/// Whether `pid` is there and has not exited.
#[cfg(target_os = "linux")]
fn runs(pid: pid_t) -> bool {
    // The state follows the command's name, which ends at the last ')'.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next())
        .is_some_and(|state| !matches!(state, 'Z' | 'X'))
}

/// Whether `pid` is there and has not exited.
#[cfg(target_os = "macos")]
fn runs(pid: pid_t) -> bool {
    // SAFETY: plain data that the call fills in; all-zero is a valid value for it.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let to = (&raw mut info).cast();
    // SAFETY: `info` is valid for `size` bytes of writes.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, to, size) };
    got == size && info.pbi_status != libc::SZOMB
}

/// How far a stop is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// None has begun.
    Runs,
    /// The polite signals are out.
    Asked,
    /// The hard one is out.
    Killed,
    /// Nothing is left, or [`KILLED_WITHIN`] is over.
    Over,
}

struct Register {
    phase: Phase,
    open: BTreeMap<u64, Held>,
    next: u64,
}

/// The register, and the one stop that passes over it.
struct Stop {
    register: Mutex<Register>,
    /// The stop is over, for a thread and for a task.
    is_over: Condvar,
    over: CancellationToken,
}

static STOP: LazyLock<Stop> = LazyLock::new(Stop::new);

impl Stop {
    fn new() -> Self {
        Self {
            register: Mutex::new(Register {
                phase: Phase::Runs,
                open: BTreeMap::new(),
                next: 0,
            }),
            is_over: Condvar::new(),
            over: CancellationToken::new(),
        }
    }

    fn register(&self) -> MutexGuard<'_, Register> {
        self.register.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(&'static self, held: Held) -> Open {
        let mut register = self.register();
        // One that starts while the daemon stops is told what the others were.
        match register.phase {
            Phase::Runs => {}
            Phase::Asked => held.ask(),
            Phase::Killed | Phase::Over => held.signal(libc::SIGKILL),
        }
        let key = register.next;
        register.next += 1;
        register.open.insert(key, held);
        Open { stop: self, key }
    }

    fn begin(&'static self) {
        let killed_at = Instant::now() + GRACE;
        let sessions = {
            let mut register = self.register();
            if register.phase != Phase::Runs {
                return;
            }
            register.phase = Phase::Asked;
            for held in register.open.values() {
                held.ask();
            }
            register.open.len()
        };
        if sessions == 0 {
            return self.is_done();
        }
        tracing::info!(
            sessions,
            grace_ms = GRACE.as_millis() as u64,
            "stop: the programs of the open SSH sessions are asked to end (#5457)"
        );
        let ends = std::thread::Builder::new()
            .name("roomlerd-session-stop".into())
            .spawn(move || self.kills_what_is_left(killed_at));
        if ends.is_err() {
            // No thread to wait in: nobody has the grace.
            self.kills_what_is_left(Instant::now());
        }
    }

    fn kills_what_is_left(&self, at: Instant) {
        let left = |register: &Register| register.open.values().filter(|held| held.runs()).count();
        while Instant::now() < at && left(&self.register()) > 0 {
            std::thread::sleep(LOOK_EVERY);
        }
        let killed = {
            let mut register = self.register();
            let killed = left(&register);
            for held in register.open.values() {
                held.signal(libc::SIGKILL);
            }
            register.phase = Phase::Killed;
            killed
        };
        let until = Instant::now() + KILLED_WITHIN;
        while Instant::now() < until && left(&self.register()) > 0 {
            std::thread::sleep(LOOK_EVERY);
        }
        self.is_done();
        tracing::info!(
            killed,
            "stop: the programs of the open SSH sessions have ended (#5457)"
        );
    }

    fn is_done(&self) {
        self.register().phase = Phase::Over;
        self.is_over.notify_all();
        self.over.cancel();
    }

    /// Waits for a stop that has begun, and no longer than it can take.
    fn finish(&self) {
        let most = GRACE + KILLED_WITHIN * 2;
        let running =
            |register: &mut Register| matches!(register.phase, Phase::Asked | Phase::Killed);
        let _ = self
            .is_over
            .wait_timeout_while(self.register(), most, running)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Waits while a stop runs. Whether there was one.
    async fn settled(&self) -> bool {
        if self.register().phase == Phase::Runs {
            return false;
        }
        self.over.cancelled().await;
        true
    }
}

/// An open session's entry in the register, for as long as its programs are the
/// session's.
#[must_use]
pub(crate) struct Open {
    stop: &'static Stop,
    key: u64,
}

impl std::fmt::Debug for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Open").field(&self.key).finish()
    }
}

impl Open {
    /// The session has ended by itself: it leaves the register, before its leader is
    /// collected. While a stop runs it stays until that is over: what its command left
    /// behind has the rest of the grace, by an id that is still ours.
    pub(crate) async fn leave(&self) {
        loop {
            {
                let mut register = self.stop.register();
                if matches!(register.phase, Phase::Runs | Phase::Over) {
                    register.open.remove(&self.key);
                    return;
                }
            }
            self.stop.over.cancelled().await;
        }
    }

    /// It leaves the register now: its owner has ended it, or goes away itself. In the
    /// middle of a stop's grace it is killed first, for nobody could do that after.
    pub(crate) fn close(&self) {
        let mut register = self.stop.register();
        if let Some(held) = register.open.remove(&self.key)
            && register.phase == Phase::Asked
        {
            held.signal(libc::SIGKILL);
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.close();
    }
}

/// A command's process group enters the register, led by `leader`, a child of ours that
/// is not collected and was started with `process_group(0)`.
///
/// Its id is its leader's pid since the start, which fails when the group cannot be made.
/// So nobody is asked for it: macOS has no answer for a process that has ended, which the
/// shell of `sleep 600 & exit` may have by now. The daemon's own group can never be meant:
/// its id is taken, so it is no child's pid.
pub(crate) fn open_group(leader: pid_t) -> Open {
    STOP.open(Held::Group(leader))
}

/// A terminal's session enters the register, led by `leader`, a child of ours that is not
/// collected and called `setsid` before it ran: its id is known as a group's is.
#[cfg(feature = "ssh-server")]
pub(crate) fn open_session(leader: pid_t) -> Open {
    STOP.open(Held::Session(leader))
}

/// A deliberate end of the daemon has begun. Only the first call counts.
pub fn begin() {
    if !crate::supervision::unit_ends_the_rest() {
        STOP.begin();
    }
}

/// The daemon leaves next: waits until the programs of its sessions are gone, at most
/// until the end of the grace and a moment. At once where [`begin`] was not said.
pub fn finish() {
    STOP.finish();
}

/// While a stop runs, the stop ends a session, not its client's leaving: waits for that.
/// Whether there was a stop.
pub(crate) async fn settled() -> bool {
    STOP.settled().await
}

/// `pid`, a child of ours, has exited. It is left to be collected (`WNOWAIT`), after its
/// entry has left the register.
///
/// It takes a thread for as long as that lasts, as `win_console`'s waiter does. The
/// per-device permit bounds how many commands there are.
pub(crate) async fn exited(pid: pid_t) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || wait_exit(pid))
        .await
        .map_err(std::io::Error::other)?
}

/// Blocks until `pid`, a child of ours, has exited, and leaves it to be collected.
fn wait_exit(pid: pid_t) -> std::io::Result<()> {
    wait_id(pid, 0)
}

/// Whether `pid` is a child of ours that nobody has collected. It does not wait.
fn is_uncollected(pid: pid_t) -> bool {
    wait_id(pid, libc::WNOHANG).is_ok()
}

/// `waitid(2)` for the exit of `pid`, which it never collects. An error says that `pid` is
/// no child of ours, or has been collected.
fn wait_id(pid: pid_t, flag: libc::c_int) -> std::io::Result<()> {
    loop {
        // SAFETY: `siginfo_t` is plain data that `waitid` fills in; all-zero is a valid
        // value for it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let how = libc::WEXITED | libc::WNOWAIT | flag;
        // SAFETY: `waitid(2)` on our own child, with a live out-pointer.
        let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, how) };
        if rc == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Set in the copy that [`goes_on_in_a_copy`] starts.
#[cfg(target_os = "macos")]
const COPY: &str = "ROOMLERD_IN_ITS_OWN_SESSION";

/// This command, once more, in a session of its own: it stops the daemon and has work left
/// after that. The first one only waits for it, and leaves with the exit code this
/// returns. `None` in the copy, which does the work.
#[cfg(target_os = "macos")]
pub fn goes_on_in_a_copy() -> std::io::Result<Option<i32>> {
    if std::env::var_os(COPY).is_some() {
        return Ok(None);
    }
    let mut copy = std::process::Command::new(std::env::current_exe()?);
    copy.args(std::env::args_os().skip(1)).env(COPY, "1");
    let ended = in_its_own_session(&mut copy).status()?;
    Ok(Some(ended.code().unwrap_or(1)))
}

/// `cmd` starts in a session and a group of its own. For work that has to outlive the
/// stop it causes: the program that ends the daemon may have been typed in one of the
/// daemon's own sessions, which ends with it.
pub fn in_its_own_session(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe, which is all a pre_exec hook may call.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use super::*;

    /// A program that hears no polite signal, in a group of its own.
    struct Deaf(Child);

    impl Deaf {
        fn starts() -> Self {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "trap '' TERM HUP; echo; exec sleep 300"])
                .stdout(std::process::Stdio::piped())
                .process_group(0);
            let mut child = cmd.spawn().unwrap();
            // Its line comes once it is deaf.
            let mut said = [0u8; 1];
            std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut said).unwrap();
            Self(child)
        }

        fn pid(&self) -> pid_t {
            self.0.id() as pid_t
        }
    }

    impl Drop for Deaf {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A stop of this test's own: the process's one is every other test's too.
    fn a_stop() -> &'static Stop {
        Box::leak(Box::new(Stop::new()))
    }

    /// Both kinds of an entry, with `leader` for the id.
    fn both(leader: pid_t) -> Vec<Held> {
        vec![
            Held::Group(leader),
            #[cfg(feature = "ssh-server")]
            Held::Session(leader),
        ]
    }

    /// The daemon's own group and session are none of a session's, nor is an id that means
    /// more than one group to `kill(2)`. A helper in the daemon's group leads none, so its
    /// pid names no group.
    #[test]
    fn the_daemons_own_group_is_never_signalled() {
        // SAFETY: they only read.
        let (own, group) = unsafe { (libc::getpid(), libc::getpgrp()) };
        for held in [own, group, 0, 1, -1].into_iter().flat_map(both) {
            assert!(!held.is_ours(), "{held:?}");
        }
        let mut helper = Command::new("sleep").arg("300").spawn().unwrap();
        Held::Group(helper.id() as pid_t).signal(libc::SIGKILL);
        assert!(runs(helper.id() as pid_t), "a group nobody leads was ended");
        helper.kill().unwrap();
        helper.wait().unwrap();
    }

    /// A program that leads a group and a session of its own and is no child of ours. Its
    /// parent, which is one, has been collected.
    struct Stranger(pid_t);

    impl Stranger {
        fn starts() -> Self {
            // macOS has no `setsid` command, and both systems have perl.
            let script = r#"exit if fork; POSIX::setsid() > 0 or die; $| = 1; print "$$\n";
                open STDOUT, ">", "/dev/null"; exec "sleep", "300""#;
            let said = Command::new("perl")
                .args(["-MPOSIX", "-e", script])
                .stderr(std::process::Stdio::null())
                .output()
                .unwrap();
            let pid = String::from_utf8(said.stdout).unwrap();
            let it = Self(pid.trim().parse().unwrap());
            // SAFETY: they only read.
            let (session, group) = unsafe { (libc::getsid(it.0), libc::getpgid(it.0)) };
            assert_eq!((session, group), (it.0, it.0));
            it
        }
    }

    impl Drop for Stranger {
        fn drop(&mut self) {
            // SAFETY: the first only reads. While it answers so, it is still that program.
            unsafe {
                if self.0 > 1 && libc::getsid(self.0) == self.0 {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }
    }

    /// The kernel gives a number out again once its process is collected and its group is
    /// empty. An entry that names somebody else's group or session by then ends nothing,
    /// and holds no stop up.
    #[test]
    fn a_number_that_is_somebody_elses_by_now_is_never_signalled() {
        let stranger = Stranger::starts();
        for held in both(stranger.0) {
            let stop = a_stop();
            let open = stop.open(held);
            let begun = Instant::now();
            stop.begin();
            let late = stop.open(held);
            drop(open);
            stop.finish();
            assert!(begun.elapsed() < GRACE / 2, "{held:?} was waited for");
            drop(late);
            std::thread::sleep(LOOK_EVERY * 4);
            assert!(runs(stranger.0), "{held:?}: a stop ended a stranger");
        }
    }

    /// `ssh node 'sleep 600 & exit'`: the shell may have ended before the daemon has
    /// written down whom it started. What it left is still the open session's.
    #[tokio::test]
    async fn a_shell_that_left_at_once_is_in_reach() {
        let mut shell = Command::new("sh")
            .args(["-c", "sleep 300 & echo $!"])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut said = String::new();
        let mut out = std::io::BufReader::new(shell.stdout.take().unwrap());
        std::io::BufRead::read_line(&mut out, &mut said).unwrap();
        let (leader, left) = (shell.id() as pid_t, said.trim().parse().unwrap());
        exited(leader).await.unwrap();
        let held = Held::Group(leader);
        assert!(
            held.is_ours() && held.runs(),
            "it has ended, and its group is ours"
        );
        let stop = a_stop();
        let open = stop.open(held);
        stop.begin();
        stop.finish();
        assert!(!runs(left), "what the shell left runs on after a stop");
        open.leave().await;
        shell.wait().unwrap();
        assert!(
            !held.is_ours(),
            "collected, and nobody signals its number again"
        );
    }

    /// One that ends while the stop runs stays in reach until that is over, so its leader
    /// is not collected before the last signal.
    #[tokio::test]
    async fn a_session_leaves_once_the_stop_is_over() {
        let (stop, program) = (a_stop(), Deaf::starts());
        let open = stop.open(Held::Group(program.pid()));
        assert!(!stop.settled().await, "no stop runs");
        stop.begin();
        let left = tokio::time::timeout(GRACE / 4, open.leave()).await;
        assert!(left.is_err(), "it left in the middle of the stop");
        assert!(runs(program.pid()), "it has its time");
        open.leave().await;
        assert_eq!(stop.register().phase, Phase::Over);
        assert!(stop.register().open.is_empty());
        assert!(!runs(program.pid()), "it was killed");
        assert!(stop.settled().await);
    }

    /// One whose owner goes away during the grace is killed first: its id is nobody's
    /// after that.
    #[test]
    fn a_session_that_is_dropped_during_the_stop_is_killed() {
        let (stop, mut program) = (a_stop(), Deaf::starts());
        let open = stop.open(Held::Group(program.pid()));
        stop.begin();
        drop(open);
        program.0.wait().unwrap();
        stop.finish();
        assert_eq!(stop.register().phase, Phase::Over);
    }

    /// With no session open a stop waits for nothing, and nothing can begin after it.
    #[test]
    fn a_stop_with_no_session_takes_no_time() {
        let stop = a_stop();
        stop.finish();
        assert_eq!(stop.register().phase, Phase::Runs, "no stop was said");
        let begun = Instant::now();
        stop.begin();
        stop.finish();
        assert!(begun.elapsed() < GRACE / 2, "{:?}", begun.elapsed());
        let mut late = Deaf::starts();
        let _open = stop.open(Held::Group(late.pid()));
        late.0.wait().unwrap();
    }

    /// What has to outlive the stop it causes leads a session of its own.
    #[test]
    fn a_command_in_its_own_session_leads_it() {
        let mut cmd = Command::new("sleep");
        let mut child = in_its_own_session(cmd.arg("300")).spawn().unwrap();
        let pid = child.id() as pid_t;
        // SAFETY: they only read.
        let (session, group) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((session, group), (pid, pid));
    }
}
