// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5457 — a stop of the daemon ends what its open SSH sessions run, on Linux and
//! macOS, and nothing else (`docs/roomler-ssh.md`, What outlives a session).
//!
//! A copy of this test binary is the daemon. It opens its sessions with the engine
//! and the terminal that `ssh.rs` opens them with, and ends through the daemon's own
//! functions. What the sessions started is watched from outside, as a person would
//! find it.
//!
//! Signal safety: a process is signalled here only by its own pid, only when a
//! program of the test wrote that pid itself, and only while its start time says
//! that it is still that process.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::exec::{Chunk, ExecEngine, ExecRequest, Redactor, RunAs};

/// Set in the copy that is the daemon: the cell's folder.
const DAEMON: &str = "ROOMLERD_TEST_SESSION_STOP";

/// How long a program may take to start and say who it is, on a busy runner.
const STARTS_WITHIN: Duration = Duration::from_secs(30);
/// launchd kills a job this long after it asked it to stop (macOS 15). systemd
/// waits 90 s.
const LAUNCHD_WAITS: Duration = Duration::from_secs(5);
/// No later than this after the daemon has gone, what a stop ends is gone too:
/// the time a busy runner takes to say so.
const GONE_WITHIN: Duration = Duration::from_millis(500);
/// How long a program that must stay is watched for.
const STILL_THERE_FOR: Duration = Duration::from_secs(2);

/// Says its pid, and runs until it is ended.
const PLAIN: &str = r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"
exec sleep 1000
"#;
/// The same, and deaf to every polite signal.
const DEAF: &str = r#"trap '' TERM HUP INT
echo $$ > "$1.tmp" && mv "$1.tmp" "$1"
while :; do sleep 0.1; done
"#;
/// The same, and it needs `$2` seconds to put its work away once it is asked to end. It
/// says nothing: its output's reader may have gone by then, and a write would end it.
const TIDY: &str = r#"exec >/dev/null 2>&1
trap 'trap "" TERM HUP; sleep "$2"; echo bye > "$1.bye"; exit 0' TERM
echo $$ > "$1.tmp" && mv "$1.tmp" "$1"
while :; do sleep 0.05; done
"#;
/// A program in a session of its own, as `setsid` starts one. macOS has no such
/// command, and both systems have perl.
const AWAY: &str = r#"exec perl -MPOSIX -e 'POSIX::setsid() > 0 or die "setsid: $!"; exec @ARGV' sh "$2" "$1"
"#;

/// A process, by its pid and its start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Proc {
    pid: i32,
    start: u64,
}

/// `pid`'s start time while it runs: not once it has exited, collected or not.
#[cfg(target_os = "linux")]
fn runs_since(pid: i32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Past the command's name, which may hold anything but ends at the last ')':
    // the state is field 3, the start time field 22.
    let rest: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
    if matches!(rest.first()?, &"Z" | &"X") {
        return None;
    }
    rest.get(19)?.parse().ok()
}

/// `pid`'s start time while it runs: not once it has exited, collected or not.
#[cfg(target_os = "macos")]
fn runs_since(pid: i32) -> Option<u64> {
    // SAFETY: plain data that the call fills in; all-zero is a valid value for it.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: `info` is valid for `size` bytes of writes.
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (got == size && info.pbi_status != libc::SZOMB)
        .then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

impl Proc {
    fn runs(&self) -> bool {
        runs_since(self.pid) == Some(self.start)
    }

    fn gone_within(&self, within: Duration) -> bool {
        holds_within(within, || !self.runs())
    }

    /// Ends it, whatever its cell found.
    fn end(&self) {
        if self.pid > 1 && self.runs() {
            // SAFETY: `kill(2)` on a process that wrote this pid for the test, and
            // that its start time says is still that one.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

fn holds_within(within: Duration, holds: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if holds() {
            return true;
        }
        if started.elapsed() >= within {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The daemon, in the copy: a runtime, and the folder its programs speak through.
struct Daemon {
    rt: Runtime,
    dir: PathBuf,
}

impl Daemon {
    /// `script` as a command that says who it is in the file `name`.
    fn program(&self, script: &str, name: &str) -> String {
        let file = self.dir.join(format!("{name}.sh"));
        std::fs::write(&file, script).unwrap();
        format!("sh {} {}", file.display(), self.dir.join(name).display())
    }

    /// Roomler SSH's one-shot (`ssh.rs`), and what its client leaving fires. Its shell
    /// has more to do after `command`, so it stays in front of the programs: a shell
    /// gives its place to a lone one, which is then the daemon's own child.
    fn command(&self, command: String) -> (JoinHandle<()>, CancellationToken) {
        let command = format!("{command}; :");
        let client = CancellationToken::new();
        let gone = client.clone();
        let run = self.rt.spawn(async move {
            let (sink, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(8);
            tokio::spawn(async move { while chunks.recv().await.is_some() {} });
            ExecEngine::new()
                .run_streamed(
                    request(command, true),
                    &Redactor::default(),
                    None,
                    sink,
                    gone,
                )
                .await;
        });
        (run, client)
    }

    /// A Fleet RPC command.
    fn fleet(&self, command: String) {
        self.rt.spawn(async move {
            ExecEngine::new()
                .run_fed(request(command, false), &Redactor::default(), None, None)
                .await
        });
    }

    /// An interactive session, to its end as `serve_pty` reads it.
    #[cfg(feature = "ssh-server")]
    fn terminal(&self, command: String) {
        self.rt.spawn(async move {
            let size = crate::pty::WinSize { cols: 80, rows: 24 };
            let mut pty =
                crate::pty::PtyProcess::spawn(Some(&command), "xterm", size, &RunAs::Daemon)
                    .await
                    .expect("a terminal");
            let mut buf = [0u8; 1024];
            while pty.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            pty.wait().await
        });
    }

    /// Whether each of `names` has said who it is within `within`.
    fn has(&self, names: &[&str], within: Duration) -> bool {
        holds_within(within, || names.iter().all(|n| self.dir.join(n).exists()))
    }

    /// The sessions are as the cell wants them. The rest is the daemon's end, which
    /// waits here until the test has looked at them.
    fn is_ready(&self) {
        std::fs::write(self.dir.join("ready"), "").unwrap();
        assert!(self.has(&["go"], STARTS_WITHIN), "the test is there");
    }

    /// `is_ready`, then a stop as `app::main` makes it.
    fn stops(self) {
        self.is_ready();
        crate::note_stopping();
        self.leaves();
    }

    /// The rest of a stop that has begun.
    fn leaves(self) {
        crate::runtime_exit::leaves(true, true);
        crate::runtime_exit::shut_down(self.rt, crate::runtime_exit::SHUTDOWN_BUDGET);
        std::process::exit(0);
    }
}

fn request(command: String, session_owned: bool) -> ExecRequest {
    ExecRequest {
        request_id: format!("t5457-{:016x}", rand::random::<u64>()),
        shell: String::new(),
        command,
        timeout_ms: 300_000,
        max_output_bytes: 0,
        cwd: None,
        caller: "test".into(),
        run_as: RunAs::Daemon,
        start_in_home: false,
        session_owned,
    }
}

/// A cell: the daemon in its copy, and what the test sees of it.
struct Cell {
    dir: tempfile::TempDir,
    copy: Child,
    /// What the daemon's programs were before its end began.
    procs: Vec<(String, Proc)>,
}

impl Drop for Cell {
    fn drop(&mut self) {
        // Bounded: a daemon behind `sudo` is not this user's to kill.
        let _ = self.copy.kill();
        let started = Instant::now();
        while matches!(self.copy.try_wait(), Ok(None)) && started.elapsed() < GONE_WITHIN {
            std::thread::sleep(Duration::from_millis(10));
        }
        for (_, proc) in &self.procs {
            proc.end();
        }
    }
}

/// `test` once more, as the daemon that `daemon` is. In that copy this does not
/// return.
fn cell(test: &str, daemon: impl FnOnce(Daemon)) -> Cell {
    cell_in(test, daemon, |copy| copy)
}

/// [`cell`], with the copy started by `started_by`.
fn cell_in(
    test: &str,
    daemon: impl FnOnce(Daemon),
    started_by: impl FnOnce(Command) -> Command,
) -> Cell {
    if let Some(dir) = std::env::var_os(DAEMON) {
        // As `run` does at its start.
        crate::supervision::set_current(crate::supervision::detect_here(None, false));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let dir = PathBuf::from(dir);
        daemon(Daemon { rt, dir });
        unreachable!("a daemon ends its process");
    }
    let dir = tempfile::tempdir().unwrap();
    let (_, module) = module_path!().split_once("::").expect("a module path");
    let mut copy = Command::new(std::env::current_exe().unwrap());
    copy.arg(format!("{module}::{test}"))
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(DAEMON, dir.path());
    let mut copy = started_by(copy);
    // To a file: a program that stays would hold a pipe open.
    let log = std::fs::File::create(dir.path().join("log")).unwrap();
    let copy = copy
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let mut cell = Cell {
        dir,
        copy,
        procs: Vec::new(),
    };
    let ready = cell.dir.path().join("ready");
    let started = Instant::now();
    while !ready.exists() {
        let ended = cell.copy.try_wait().unwrap();
        assert!(
            ended.is_none() && started.elapsed() < STARTS_WITHIN * 2,
            "the daemon never had its sessions: {ended:?} {}",
            cell.said()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    cell
}

impl Cell {
    fn said(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    /// The pid that a program wrote to `file`.
    fn pid(file: &Path) -> Option<i32> {
        std::fs::read_to_string(file).ok()?.trim().parse().ok()
    }

    /// The program that says who it is in `name`, running now.
    fn sees(&mut self, name: &str) -> Proc {
        let pid = Self::pid(&self.dir.path().join(name)).expect("a pid");
        let start = runs_since(pid).unwrap_or_else(|| panic!("{name} ({pid}) does not run"));
        let proc = Proc { pid, start };
        self.procs.push((name.into(), proc));
        proc
    }

    /// Whether the program `name` had the time to put its work away.
    fn put_away(&self, name: &str) -> bool {
        self.dir.path().join(format!("{name}.bye")).exists()
    }

    /// Lets the daemon end, and waits for that: how long it took, and its exit code.
    fn ends(&mut self) -> (Duration, Option<i32>) {
        std::fs::write(self.dir.path().join("go"), "").unwrap();
        let started = Instant::now();
        loop {
            if let Some(status) = self.copy.try_wait().unwrap() {
                return (started.elapsed(), status.code());
            }
            assert!(
                started.elapsed() < STARTS_WITHIN,
                "the daemon does not end: {}",
                self.said()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// [`ends`](Self::ends), for a stop: in the time that launchd gives it.
    fn stops(&mut self) -> Duration {
        let (took, code) = self.ends();
        assert_eq!(code, Some(0), "{}", self.said());
        assert!(took < LAUNCHD_WAITS, "the stop took {took:?}");
        took
    }
}

/// What the issue is about: the program of an open command, one that command put in
/// the background, one behind another shell, and one whose shell left at once.
#[test]
fn a_stop_ends_what_an_open_command_runs() {
    let mut cell = cell("a_stop_ends_what_an_open_command_runs", |d| {
        let (runs, back) = (d.program(PLAIN, "runs"), d.program(PLAIN, "back"));
        let deep = d.program(PLAIN, "deep");
        d.command(format!(
            "{back} > /dev/null 2>&1 & sh -c '{deep}; :' & {runs}"
        ));
        d.command(format!("{} & exit", d.program(PLAIN, "left")));
        assert!(d.has(&["runs", "back", "deep", "left"], STARTS_WITHIN));
        d.stops();
    });
    let procs = ["runs", "back", "deep", "left"].map(|name| (name, cell.sees(name)));
    cell.stops();
    for (name, proc) in procs {
        assert!(proc.gone_within(GONE_WITHIN), "{name} runs on after a stop");
    }
}

/// A program that does not hear a polite signal is killed, and the stop has its end
/// in time for launchd.
#[test]
fn a_program_deaf_to_a_polite_signal_is_killed() {
    let mut cell = cell("a_program_deaf_to_a_polite_signal_is_killed", |d| {
        d.command(d.program(DEAF, "deaf"));
        assert!(d.has(&["deaf"], STARTS_WITHIN));
        d.stops();
    });
    let deaf = cell.sees("deaf");
    cell.stops();
    assert!(deaf.gone_within(GONE_WITHIN), "it runs on after a stop");
}

/// The polite signal comes first, and a program has the time to put its work away.
#[test]
fn a_program_is_asked_before_it_is_killed() {
    let mut cell = cell("a_program_is_asked_before_it_is_killed", |d| {
        d.command(format!("{} 0.3", d.program(TIDY, "tidy")));
        assert!(d.has(&["tidy"], STARTS_WITHIN));
        d.stops();
    });
    let tidy = cell.sees("tidy");
    cell.stops();
    assert!(tidy.gone_within(GONE_WITHIN), "it runs on after a stop");
    assert!(cell.put_away("tidy"), "it had no time to put its work away");
}

/// It keeps that time when its client leaves in the middle of the stop, which kills a
/// command at once on any other day: the carrier goes with the daemon.
#[test]
fn a_client_that_goes_during_the_stop_takes_no_time_away() {
    let mut cell = cell(
        "a_client_that_goes_during_the_stop_takes_no_time_away",
        |d| {
            let (_run, client) = d.command(format!("{} 0.3", d.program(TIDY, "tidy")));
            assert!(d.has(&["tidy"], STARTS_WITHIN));
            d.is_ready();
            crate::note_stopping();
            client.cancel();
            d.leaves();
        },
    );
    let tidy = cell.sees("tidy");
    cell.stops();
    assert!(tidy.gone_within(GONE_WITHIN), "it runs on after a stop");
    assert!(cell.put_away("tidy"), "it had no time to put its work away");
}

/// All sessions together: four that hear nothing take the time of one.
#[test]
fn sessions_end_together_not_one_after_another() {
    const NAMES: [&str; 4] = ["one", "two", "three", "four"];
    let mut cell = cell("sessions_end_together_not_one_after_another", |d| {
        for name in NAMES {
            d.command(d.program(DEAF, name));
        }
        assert!(d.has(&NAMES, STARTS_WITHIN));
        d.stops();
    });
    let procs = NAMES.map(|name| (name, cell.sees(name)));
    let took = cell.stops();
    for (name, proc) in procs {
        assert!(proc.gone_within(GONE_WITHIN), "{name} runs on after a stop");
    }
    assert!(took < Duration::from_millis(3_500), "it took {took:?}");
}

/// A session that starts while the daemon stops ends with the rest.
#[test]
fn a_session_that_starts_during_the_stop_ends_too() {
    let mut cell = cell("a_session_that_starts_during_the_stop_ends_too", |d| {
        d.command(d.program(DEAF, "deaf"));
        assert!(d.has(&["deaf"], STARTS_WITHIN));
        d.is_ready();
        crate::note_stopping();
        d.command(d.program(DEAF, "late"));
        // On a build that ends it at once it may never say who it is.
        d.has(&["late"], Duration::from_millis(500));
        d.leaves();
    });
    let deaf = cell.sees("deaf");
    cell.stops();
    let late = Cell::pid(&cell.dir.path().join("late"))
        .and_then(|pid| runs_since(pid).map(|start| Proc { pid, start }));
    if let Some(late) = late {
        cell.procs.push(("late".into(), late));
        assert!(late.gone_within(GONE_WITHIN), "it runs on after a stop");
    }
    assert!(deaf.gone_within(GONE_WITHIN), "deaf runs on after a stop");
}

/// A terminal's jobs each have a group of their own, and one that ignores the
/// hang-up goes on when its client leaves. A stop ends it.
#[cfg(feature = "ssh-server")]
#[test]
fn a_stop_ends_a_terminals_jobs() {
    let mut cell = cell("a_stop_ends_a_terminals_jobs", |d| {
        let (deaf, runs) = (d.program(DEAF, "job"), d.program(PLAIN, "runs"));
        d.terminal(format!("set -m; {deaf} & {runs}; :"));
        assert!(d.has(&["job", "runs"], STARTS_WITHIN));
        d.stops();
    });
    let procs = ["job", "runs"].map(|name| (name, cell.sees(name)));
    cell.stops();
    for (name, proc) in procs {
        assert!(proc.gone_within(GONE_WITHIN), "{name} runs on after a stop");
    }
}

/// A device that was removed ends through no stop (`run_end`), and by its own choice
/// all the same.
#[test]
fn a_removed_device_ends_them_too() {
    let mut cell = cell("a_removed_device_ends_them_too", |d| {
        d.command(d.program(PLAIN, "runs"));
        assert!(d.has(&["runs"], STARTS_WITHIN));
        d.is_ready();
        // Within the runtime, as the signalling loop does.
        d.rt.block_on(async { crate::run_end::exit_removed() })
    });
    let runs = cell.sees("runs");
    let (took, code) = cell.ends();
    assert_eq!(code, Some(crate::watchdog::AGENT_DELETED_EXIT_CODE));
    assert!(took < LAUNCHD_WAITS, "the end took {took:?}");
    assert!(runs.gone_within(GONE_WITHIN), "it runs on after the end");
}

/// What stays through a stop: what a command that had ENDED left running, a program
/// that left the session by itself, and what a Fleet RPC command runs, which may be
/// what stops this daemon.
#[test]
fn a_stop_leaves_what_no_open_session_holds() {
    let mut cell = cell("a_stop_leaves_what_no_open_session_holds", |d| {
        let left = d.program(PLAIN, "left");
        let (ended, _client) = d.command(format!("{left} > /dev/null 2>&1 & exit 0"));
        within(&d.rt, ended);
        let own = d.program(PLAIN, "own");
        let own = own.split(' ').nth(1).unwrap().to_string();
        let away = d.program(AWAY, "away");
        // `away.sh` hands its place to `own.sh`, which says who it is as `away`.
        let runs = d.program(PLAIN, "runs");
        d.command(format!("{away} {own} & {runs}"));
        let mate = d.program(PLAIN, "mate");
        d.fleet(format!("{} & {mate}", d.program(PLAIN, "fleet")));
        assert!(d.has(&["left", "away", "runs", "fleet", "mate"], STARTS_WITHIN));
        d.stops();
    });
    let stay = ["left", "away", "fleet"].map(|name| (name, cell.sees(name)));
    for name in ["runs", "mate"] {
        cell.sees(name);
    }
    cell.stops();
    std::thread::sleep(STILL_THERE_FOR);
    for (name, proc) in stay {
        assert!(proc.runs(), "{name} ended with a stop");
    }
}

/// `run` to its end.
fn within(rt: &Runtime, run: impl Future<Output = Result<(), tokio::task::JoinError>>) {
    rt.block_on(async { tokio::time::timeout(STARTS_WITHIN, run).await })
        .expect("the command ends")
        .unwrap();
}

/// Under systemd, for real: these two run the daemon in a unit with the name of one
/// of ours, on GitHub's runner alone.
#[cfg(target_os = "linux")]
mod in_a_unit_of_ours {
    use super::*;

    /// `false`, and a line, off GitHub's runner. The copy has only the cell's folder.
    fn runs_here(test: &str) -> bool {
        let here = std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
            || std::env::var_os(DAEMON).is_some();
        if !here {
            eprintln!("SKIPPED {test}: it makes a system unit, so only GitHub's runner runs it");
        }
        here
    }

    fn sudo(args: &[&str]) -> bool {
        let mut sudo = Command::new("sudo");
        sudo.arg("-n").args(args).status().unwrap().success()
    }

    /// Stops the unit, whatever its cell found.
    struct Unit(&'static str);

    impl Drop for Unit {
        fn drop(&mut self) {
            sudo(&["systemctl", "kill", "--signal=SIGKILL", self.0]);
            sudo(&["systemctl", "stop", self.0]);
        }
    }

    /// `copy`, started in the unit `unit` behind the words of `before`.
    fn in_unit(copy: Command, unit: &str, before: &[&str]) -> Command {
        let dir = copy.get_envs().find(|(key, _)| *key == DAEMON);
        let dir = dir.and_then(|(_, dir)| dir).expect("the cell's folder");
        let mut run = Command::new("sudo");
        run.args(["-n", "systemd-run", "--quiet", "--wait", "--pipe"])
            .args(["--collect", &format!("--unit={unit}")])
            .arg(format!("--setenv={DAEMON}={}", dir.to_str().unwrap()));
        // A build with FFmpeg finds its libraries by it, and a unit starts with none.
        if let Ok(libraries) = std::env::var("LD_LIBRARY_PATH") {
            run.arg(format!("--setenv=LD_LIBRARY_PATH={libraries}"));
        }
        run.args(before)
            .arg(copy.get_program())
            .args(copy.get_args());
        run
    }

    /// systemd ends the unit's cgroup itself and waits 90 s before it kills, so the
    /// daemon takes no part in it: a program that needs 2 s has them.
    #[test]
    fn a_program_keeps_the_time_systemd_gives_it() {
        const TEST: &str = "in_a_unit_of_ours::a_program_keeps_the_time_systemd_gives_it";
        if !runs_here(TEST) {
            return;
        }
        let _unit = Unit("roomlerd.service");
        let mut cell = cell_in(
            TEST,
            |d| {
                d.command(format!("{} 2", d.program(TIDY, "tidy")));
                assert!(d.has(&["tidy"], STARTS_WITHIN));
                d.stops();
            },
            |copy| in_unit(copy, "roomlerd.service", &[]),
        );
        let tidy = cell.sees("tidy");
        let (_, code) = cell.ends();
        assert_eq!(code, Some(0), "{}", cell.said());
        assert!(tidy.gone_within(GONE_WITHIN), "it outlived its unit");
        assert!(cell.put_away("tidy"), "it had not the time systemd gives");
    }

    /// A daemon that somebody started from a shell of the unit is in its cgroup and
    /// has its environment, and is not its main process: nothing ends what it runs
    /// when it leaves. So it does that itself.
    #[test]
    fn an_orphan_in_the_units_cgroup_ends_them_itself() {
        const TEST: &str = "in_a_unit_of_ours::an_orphan_in_the_units_cgroup_ends_them_itself";
        if !runs_here(TEST) {
            return;
        }
        let _unit = Unit("roomler.service");
        let mut cell = cell_in(
            TEST,
            |d| {
                d.command(d.program(PLAIN, "runs"));
                assert!(d.has(&["runs"], STARTS_WITHIN));
                d.stops();
            },
            |copy| {
                // The shell stays, as the unit's main process.
                let before = ["sh", "-c", "\"$@\" & wait $!; : > \"$0\"; sleep 1000"];
                let dir = copy.get_envs().find(|(key, _)| *key == DAEMON);
                let dir = PathBuf::from(dir.and_then(|(_, dir)| dir).unwrap());
                let left = dir.join("left");
                let before = [&before[..], &[left.to_str().unwrap()]].concat();
                in_unit(copy, "roomler.service", &before)
            },
        );
        let runs = cell.sees("runs");
        std::fs::write(cell.dir.path().join("go"), "").unwrap();
        let left = cell.dir.path().join("left");
        assert!(
            holds_within(STARTS_WITHIN, || left.exists()),
            "the daemon does not end: {}",
            cell.said()
        );
        assert!(runs.gone_within(GONE_WITHIN), "it runs on after a stop");
    }
}

/// The one place, and the ends that pass it: each arm of the run loop, with the exit
/// behind it, and the ends that have no stop. A new one joins them here.
#[test]
fn every_deliberate_end_passes_the_one_place() {
    let count = |src: &str, needle: &str| {
        let code = src.split("\nmod tests {").next().unwrap();
        code.split_whitespace()
            .collect::<String>()
            .matches(needle)
            .count()
    };
    let (app, run_end) = (include_str!("app.rs"), include_str!("run_end.rs"));
    assert_eq!(count(app, "=>{roomlerd::note_stopping();"), 3, "the arms");
    assert_eq!(count(app, "shut_down_runtime(rt);"), 2, "both mains");
    let stop = "runtime_exit::begin();#[cfg(unix)]session_stop::begin();";
    assert_eq!(count(include_str!("lib.rs"), stop), 1);
    let exit = "crate::session_stop::finish();";
    assert_eq!(count(include_str!("runtime_exit.rs"), exit), 1);
    for (function, before) in [
        ("exit_deliberately(", "->!{"),
        ("mark_quit_by_macos()", "{"),
    ] {
        let (_, body) = run_end.split_once(&format!("pub fn {function}")).unwrap();
        let body = body.split("\n}").next().unwrap();
        let begins = format!("{before}#[cfg(unix)]crate::session_stop::begin();");
        assert_eq!(count(body, &begins), 1, "{function}");
        assert_eq!(count(body, exit), 1, "{function}");
    }
}

/// What stops the daemon and has work left after it may have been typed in one of the
/// daemon's sessions, so it goes on outside of it: the updater's two programs, a Mac's
/// conversion to one row, and its two service commands.
#[test]
fn what_outlives_the_stop_it_causes_has_its_own_session() {
    for (src, call, times) in [
        (
            include_str!("updater.rs"),
            "crate::session_stop::in_its_own_session(",
            2,
        ),
        (
            include_str!("one_row.rs"),
            "                    libc::setsid();",
            1,
        ),
        (
            include_str!("service.rs"),
            "        goes_on_outside_the_session()?;",
            2,
        ),
    ] {
        assert_eq!(src.matches(call).count(), times, "{call}");
    }
}

/// A command that asks for something that ends the daemon has its work done: on Linux
/// no script of the package stops or restarts it, so `apt install` typed in a session
/// is never cut.
#[test]
fn no_script_of_the_linux_package_stops_the_daemon() {
    for script in [
        include_str!("../packaging/linux/debian/postinst"),
        include_str!("../packaging/linux/debian/prerm"),
        include_str!("../packaging/linux/debian/postrm"),
    ] {
        let code = script.lines().filter(|l| !l.trim().starts_with('#'));
        for line in code {
            let names_it = ["roomlerd", "roomler.service", "kill"];
            assert!(
                !names_it.iter().any(|name| line.contains(name)),
                "it could end the session that installs the package: {line}"
            );
        }
    }
}
