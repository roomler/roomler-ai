// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3972 — the tray's own WebKit helper processes end with the tray (Linux).
//!
//! WebKitGTK runs the tray's pages and their network in processes of their
//! own (`WebKitWebProcess`, `WebKitNetworkProcess`): children of the tray, in
//! its cgroup, its process group and its session. Nothing signals them when
//! the tray stops. The unit the daemon starts the tray in is
//! `KillMode=process` (#2729), so systemd signals the tray alone, because a
//! browser the tray opened sits in that cgroup and that process group too. A
//! helper goes only by noticing that its connection to the tray closed, and
//! one that is stuck does not notice: it ran on until the next boot.
//!
//! So a small process beside the tray watches it, and once the tray is gone,
//! however it went (Quit, a stop, an update's restart, a crash, a log-out
//! that takes its display), ends the helpers that have not gone by themselves
//! within [`GRACE`].
//!
//! ⚠️ **It can end nothing that is not the tray's own.** It signals through
//! pidfds alone, never by a pid, a name, a process group or a cgroup, and it
//! holds one only of a process it read, WHILE THE TRAY LIVED, as a child of
//! the tray itself that runs a WebKit helper's program ([`learn`]):
//!
//! * a browser, a file manager or a player the tray opened may be the tray's
//!   child, and does not run that program;
//! * the helpers of a WebKit browser run it, and are that browser's children;
//! * a pid used again by a stranger is another process than the one the pidfd
//!   names, and a signal through it reaches nobody.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// The programs WebKitGTK starts for its own use.
const PROGRAMS: [&str; 3] = [
    "WebKitWebProcess",
    "WebKitNetworkProcess",
    "WebKitGPUProcess",
];

/// How often the watcher looks for a helper it does not hold yet. A helper
/// younger than this when the tray goes is left to WebKit, as all were before.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// How long the helpers have, from the tray's end, to finish by themselves:
/// they notice the closed connection, write what a page stored, and exit
/// (under a second where they are not stuck).
const GRACE: Duration = Duration::from_secs(3);

/// The watcher's own process name. ⚠️ Not `roomler-desktop`: the daemon takes
/// a process of that name for a running tray (`pgrep -x`,
/// `companion_running_for_uid`), and restarts it after an update
/// (`replaced_companion_pids`).
const NAME: &std::ffi::CStr = c"roomler-helpers";

/// A process, by a descriptor that names it and no later user of its pid.
struct Held {
    pid: u32,
    fd: OwnedFd,
}

impl Held {
    /// `None` where it is gone, or on a kernel without pidfds (before 5.3).
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: takes a pid and flags, touches no memory of ours; what it
        // returns is a new descriptor nobody else owns.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        // SAFETY: as above, checked not to be the error value.
        (fd >= 0).then(|| Self {
            pid,
            fd: unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) },
        })
    }

    /// Whether it ended, waiting for that until `deadline`.
    fn ended_by(&self, deadline: Instant) -> bool {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let mut poll = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd of ours, which outlives the call.
            let n = unsafe { libc::poll(&mut poll, 1, left.as_millis() as libc::c_int) };
            if n > 0 {
                return true;
            }
            if n < 0 {
                // Interrupted: look again, and never spin on an error that stays.
                std::thread::sleep(left.min(Duration::from_millis(50)));
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }

    fn kill(&self) -> bool {
        // SAFETY: a signal through a descriptor we own; the null siginfo asks
        // for `kill`'s own.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        sent == 0
    }
}

/// Start the watcher beside this process, the tray.
///
/// ⚠️ Before any thread exists: the watcher is a fork that goes on in this
/// program's own code, and a fork of a threaded process may not.
pub fn end_with_the_tray() {
    let tray = std::process::id();
    // SAFETY: called first in `main`, with one thread (above).
    if unsafe { libc::fork() } != 0 {
        return;
    }
    // SAFETY: our own name and signal dispositions. Ignored, because whoever
    // stops the tray by its command line reaches this process too, and it goes
    // by itself once the tray has.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, NAME.as_ptr());
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(signal, libc::SIG_IGN);
        }
    }
    // SAFETY: reads our own parent. Another parent means the tray is gone
    // already, and the descriptor may name a stranger.
    if let Some(gone) = Held::open(tray).filter(|_| unsafe { libc::getppid() } as u32 == tray) {
        watch(&gone);
    }
    // SAFETY: ends this process at once: nothing here is the tray's to clean up.
    unsafe { libc::_exit(0) }
}

/// Until the tray is gone, hold its helpers; then end the ones that stay.
fn watch(tray: &Held) {
    let mut helpers = Vec::new();
    loop {
        learn(tray.pid, &mut helpers);
        if tray.ended_by(Instant::now() + LOOK_EVERY) {
            break;
        }
    }
    let stayed = end(helpers, GRACE);
    if stayed > 0 {
        use std::io::Write;
        // The unit's journal, where there is one. Never `eprintln!`, which
        // panics where stderr is gone.
        let _ = writeln!(
            std::io::stderr(),
            "roomler-desktop: ended {stayed} WebKit helper process(es) that ran on after the tray \
             stopped (#3972)"
        );
    }
}

/// Hold every helper of the live tray `tray` that `held` does not have yet,
/// and drop the ones that ended.
///
/// ⚠️ The descriptor first, then the look at what it names: a process that is
/// still alive after the look is the one looked at.
fn learn(tray: u32, held: &mut Vec<Held>) {
    held.retain(|h| !h.ended_by(Instant::now()));
    for pid in children(tray) {
        if held.iter().any(|h| h.pid == pid) {
            continue;
        }
        if let Some(helper) = Held::open(pid)
            && parent(pid) == Some(tray)
            && runs_a_helper_program(pid)
            && !helper.ended_by(Instant::now())
        {
            held.push(helper);
        }
    }
}

/// End what is still running `grace` from now. How many that were.
fn end(held: Vec<Held>, grace: Duration) -> usize {
    let deadline = Instant::now() + grace;
    held.into_iter()
        .filter(|h| !h.ended_by(deadline) && h.kill())
        .count()
}

/// The children of `pid`, whichever of its threads started them.
fn children(pid: u32) -> Vec<u32> {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    threads
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|list| {
            list.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

/// The parent of `pid`: the second field after its name, which stands in
/// parentheses and may hold anything.
fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `pid` runs one of WebKit's [`PROGRAMS`]. A package update may have
/// replaced the file since, and the link then says so.
fn runs_a_helper_program(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
        let exe = exe.to_string_lossy();
        let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
        exe.rsplit('/')
            .next()
            .is_some_and(|name| PROGRAMS.contains(&name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    /// A tray of stand-ins: a shell that starts what the test names, under a
    /// folder of programs that are copies of that shell. Each waits on the
    /// tray's stdin, so nothing outlives the test's own end of it.
    struct Tray {
        shell: Child,
        /// Apart from `shell`, whose `wait` would close it.
        stdin: Option<std::process::ChildStdin>,
        said: std::io::Lines<BufReader<std::process::ChildStdout>>,
        _programs: tempfile::TempDir,
    }

    impl Tray {
        fn start(script: &str) -> Self {
            let programs = tempfile::tempdir().expect("a folder");
            let sh = std::fs::canonicalize("/bin/sh").expect("a shell");
            for name in PROGRAMS.iter().copied().chain(["browser"]) {
                // By `cp`: a file this process had open to write is "busy" to
                // run while another test's fork still holds it.
                let copied = Command::new("cp")
                    .arg(&sh)
                    .arg(programs.path().join(name))
                    .status();
                assert!(copied.expect("cp runs").success());
            }
            std::fs::write(programs.path().join("stay"), "echo $1 $$\nread _ <&3\n")
                .expect("a script");
            std::fs::write(
                programs.path().join("browse"),
                "./WebKitWebProcess ./stay browsers-helper &\n. ./stay\n",
            )
            .expect("a script");
            let mut shell = Command::new(&sh)
                .arg("-c")
                .arg(format!("exec 3<&0\n{script}\nread _"))
                .current_dir(programs.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("the tray's stand-in");
            let said = BufReader::new(shell.stdout.take().expect("its output")).lines();
            Self {
                stdin: shell.stdin.take(),
                shell,
                said,
                _programs: programs,
            }
        }

        /// The next `n` stand-ins that are up, by the name each says.
        fn up(&mut self, n: usize) -> std::collections::HashMap<String, Held> {
            (0..n)
                .map(|_| {
                    let line = self.said.next().expect("a stand-in").expect("its line");
                    let (name, pid) = line.split_once(' ').expect("a name and a pid");
                    let held = Held::open(pid.parse().expect("a pid")).expect("it runs");
                    (name.to_string(), held)
                })
                .collect()
        }

        fn stop(&mut self) {
            self.shell.kill().expect("stopped");
            self.shell.wait().expect("gone");
        }
    }

    fn runs(process: &Held) -> bool {
        !process.ended_by(Instant::now() + Duration::from_millis(300))
    }

    fn pids(held: &[Held]) -> Vec<u32> {
        let mut pids: Vec<u32> = held.iter().map(|h| h.pid).collect();
        pids.sort_unstable();
        pids
    }

    /// #3972 — a tray with two helpers of its own and a WebKit browser it
    /// opened, all in one process group and one cgroup. Once the tray stops,
    /// its own helpers end, though neither of them notices by itself. The
    /// browser and the browser's own helper, which runs the same program, run
    /// on.
    #[test]
    fn a_stopped_trays_own_helpers_end_and_what_it_opened_runs_on() {
        let mut tray = Tray::start(
            "./WebKitWebProcess ./stay page &\n\
             ./WebKitNetworkProcess ./stay network &\n\
             ./browser ./browse browser &",
        );
        let up = tray.up(4);
        let mut held = Vec::new();
        learn(tray.shell.id(), &mut held);
        let mut own = vec![up["page"].pid, up["network"].pid];
        own.sort_unstable();
        assert_eq!(pids(&held), own, "the tray's own helpers, and nothing else");
        // Another look holds none of them twice.
        learn(tray.shell.id(), &mut held);
        assert_eq!(pids(&held), own);

        tray.stop();
        for (name, process) in &up {
            assert!(runs(process), "{name} did not outlive the tray by itself");
        }
        assert_eq!(end(held, Duration::from_millis(100)), 2);
        assert!(!runs(&up["page"]), "the tray's page process runs on");
        assert!(!runs(&up["network"]), "the tray's network process runs on");
        assert!(runs(&up["browser"]), "the browser was ended");
        assert!(
            runs(&up["browsers-helper"]),
            "the browser's helper was ended"
        );
        // What is orphaned is nobody's to hold: only a live tray's child is.
        let mut late = Vec::new();
        learn(up["browser"].pid, &mut late);
        assert_eq!(pids(&late), [up["browsers-helper"].pid], "its own parent's");
        let mut stranger = Vec::new();
        learn(tray.shell.id(), &mut stranger);
        assert!(stranger.is_empty(), "a tray that is gone has no children");
    }

    /// #3972 — a helper that goes by itself within the grace is not signalled,
    /// and one that ended while the tray lived is held no longer.
    #[test]
    fn a_helper_that_goes_by_itself_is_left_to_it() {
        let mut tray = Tray::start("./WebKitWebProcess ./stay page &");
        let up = tray.up(1);
        let mut held = Vec::new();
        learn(tray.shell.id(), &mut held);
        assert_eq!(pids(&held), [up["page"].pid]);
        // The stand-in for a closed connection: its stdin ends with the tray's.
        drop(tray.stdin.take());
        assert_eq!(end(held, Duration::from_secs(20)), 0, "it was signalled");
        assert!(!runs(&up["page"]));
        tray.stop();
    }

    /// #3972 — the daemon tells a tray by its process name, of which the
    /// kernel keeps 15 bytes: the watcher's is another one within those.
    #[test]
    fn the_watchers_process_name_is_not_the_trays() {
        let kept = |name: &std::ffi::CStr| name.to_bytes().iter().take(15).copied().collect();
        let (watcher, tray): (Vec<u8>, Vec<u8>) = (kept(NAME), kept(c"roomler-desktop"));
        assert_ne!(
            watcher, tray,
            "the daemon would take the watcher for a tray"
        );
    }
}
