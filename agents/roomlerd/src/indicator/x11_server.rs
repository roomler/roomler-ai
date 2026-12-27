// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2029 — the account that an X server runs as, where this process's own user
//! namespace does not say it.
//!
//! The per-user unit's sandbox (`roomler.service`) puts the daemon in a user
//! namespace that maps the person's account and no other, so the kernel names
//! a server that root runs by the overflow uid there (`nobody`), as it does
//! every account the namespace has no number for. Where a display manager runs
//! the X server as root, that server can be the session's own all the same
//! (`super::x11`, "Whose X server").
//!
//! The person's service manager runs outside that namespace. [`Outside`] has
//! it start one short-lived unit, this same program ([`answer_query`]), with
//! the connected socket as its standard input. It prints the account that the
//! kernel names for that very connection, which the panel then uses.
//!
//! - Asked only where the number read here is the overflow uid and this
//!   namespace does not map root. Anything else is what it says it is.
//! - Within [`WITHIN`] for a question, one at a time, by absolute paths and
//!   fixed arguments, with no environment but the service manager's address.
//! - One line with one number is an answer ([`Answer::Uid`]). A unit that is
//!   late, does not start, fails or says anything else is none: there is no
//!   panel then, and the log says which of them it was.

#![cfg(all(target_os = "linux", feature = "viewer-indicator-x11"))]

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use super::x11::server_uid;

/// How long a question waits for all it asks outside, inside the 2 s that it
/// waits for its panel (`x11_ask::UP_WITHIN`).
pub(super) const WITHIN: Duration = Duration::from_secs(1);

/// The whole command line of the unit's program ([`answer_query`]).
const VERB: &str = "socket-peer-uid";

/// What outside this user namespace says of a server's account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// Nobody was asked: the number read here is what the account has.
    NotAsked,
    /// The account's own number.
    Uid(u32),
    /// No answer in time.
    Late,
    /// The unit did not start, or it ended without a number.
    NotStarted,
}

/// How an account is asked about outside this user namespace: what this
/// process knows of the namespace, and the two programs of the question.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Outside {
    /// The number that stands for every account the namespace has none for.
    pub(super) overflow_uid: u32,
    /// The accounts the namespace maps, as `/proc/self/uid_map` has them.
    pub(super) uid_map: String,
    pub(super) systemd_run: PathBuf,
    /// This program, which the unit runs.
    pub(super) exe: PathBuf,
}

impl Outside {
    pub(super) fn ours() -> Self {
        let read = |path| std::fs::read_to_string(path).unwrap_or_default();
        let exe = std::env::current_exe().unwrap_or_default();
        Self {
            overflow_uid: read("/proc/sys/kernel/overflowuid")
                .trim()
                .parse()
                .unwrap_or(65534),
            uid_map: read("/proc/self/uid_map"),
            systemd_run: "/usr/bin/systemd-run".into(),
            // The path outlives the file a package update replaced.
            exe: crate::updater::strip_deleted_suffix(&exe).unwrap_or(exe),
        }
    }

    /// The account that the server of `connection` runs as outside this user
    /// namespace, where `here`, the number read inside it, stands for every
    /// account it does not map. By `by`.
    pub(super) fn uid(&self, connection: &UnixStream, here: u32, by: Instant) -> Answer {
        if stands_for_root(here, self.overflow_uid, &self.uid_map) {
            self.ask(connection, by)
        } else {
            Answer::NotAsked
        }
    }

    /// Have the person's service manager start this program outside this
    /// namespace, with `connection` as its standard input.
    fn ask(&self, connection: &UnixStream, by: Instant) -> Answer {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _this_one = loop {
            match ONE_AT_A_TIME.try_lock() {
                Ok(free) => break free,
                Err(TryLockError::Poisoned(free)) => break free.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < by => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => return Answer::Late,
            }
        };
        if Instant::now() >= by {
            return Answer::Late;
        }
        let Ok(stdin) = connection.try_clone() else {
            return Answer::NotStarted;
        };
        let mut unit = Command::new(&self.systemd_run);
        // Collected when it failed too, and ended by the manager if it stands
        // once nobody waits for it.
        unit.args(["--user", "--quiet", "--collect", "--wait", "--pipe"])
            .args(["--property=RuntimeMaxSec=1", "--"])
            .arg(&self.exe)
            .arg(VERB)
            .env_clear()
            // SAFETY: geteuid reads our own credentials; it cannot fail.
            .env("XDG_RUNTIME_DIR", unsafe {
                format!("/run/user/{}", libc::geteuid())
            })
            .stdin(OwnedFd::from(stdin));
        match said(unit, by) {
            Ok(text) => one_uid(&text).map_or(Answer::NotStarted, Answer::Uid),
            Err(none) => none,
        }
    }
}

/// Whether `uid` may be root's, unnamed: it is the overflow uid, in a user
/// namespace that maps accounts and not root (`/proc/self/uid_map`'s lines
/// are a first uid inside, its uid outside, and how many).
fn stands_for_root(uid: u32, overflow_uid: u32, uid_map: &str) -> bool {
    let mut first = uid_map.lines().map(|line| line.split_whitespace().next());
    uid == overflow_uid
        && !uid_map.trim().is_empty()
        && first.all(|uid| uid.is_some_and(|uid| uid != "0"))
}

/// What `command` prints by `by`, no more than a number needs and only if it
/// succeeds. It is killed and waited for otherwise, and the answer says why
/// there is none.
fn said(mut command: Command, by: Instant) -> Result<String, Answer> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Answer::NotStarted)?;
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(out) = child.stdout.take() {
        // On a thread, because the read has no limit of its own. It ends with
        // the last writer, and drops what comes past its few bytes.
        let _ = std::thread::Builder::new().spawn(move || {
            let mut text = String::new();
            let read = out.take(32).read_to_string(&mut text);
            let _ = tx.send(read.map(|_| text));
        });
    }
    let text = rx.recv_timeout(by.saturating_duration_since(Instant::now()));
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(Answer::NotStarted),
            Ok(None) if text.is_ok() && Instant::now() < by => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Answer::Late);
            }
        }
    }
    text.map_err(|_| Answer::Late)?
        .map_err(|_| Answer::NotStarted)
}

/// The number on the one line of `text`.
fn one_uid(text: &str) -> Option<u32> {
    let digits = text.strip_suffix('\n')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// Answers [`VERB`] when that is this process's whole command line, and says
/// whether it was: the uid at the other end of the Unix socket that is its
/// standard input.
pub(super) fn answer_query() -> bool {
    if !is_the_query(std::env::args_os().skip(1)) {
        return false;
    }
    match uid_behind(std::io::stdin().as_fd()) {
        Some(uid) => println!("{uid}"),
        None => {
            eprintln!("standard input is not a connected Unix socket");
            std::process::exit(1);
        }
    }
    true
}

/// Whether `args` are the unit's whole command line: the verb, and nothing
/// after it.
fn is_the_query(mut args: impl Iterator<Item = OsString>) -> bool {
    args.next().as_deref() == Some(OsStr::new(VERB)) && args.next().is_none()
}

/// The uid at the other end of `socket`, `None` where it is no Unix socket or
/// has no other end (the kernel then says -1, or refuses).
fn uid_behind(socket: BorrowedFd<'_>) -> Option<u32> {
    let socket = UnixStream::from(socket.try_clone_to_owned().ok()?);
    server_uid(&socket).ok().filter(|uid| *uid != u32::MAX)
}

/// A stand-in for `systemd-run`, for this module's cells and the panel's.
#[cfg(test)]
pub(super) mod stand_in {
    use super::Outside;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    /// The accounts of a user namespace: every one, or a person's alone.
    pub(crate) const ALL: &str = "         0          0 4294967295\n";
    pub(crate) const MINE: &str = "      1000       1000          1\n";

    /// One stand-in at a time: a question waits for the one before it,
    /// whichever cell asked it.
    pub(super) fn alone() -> MutexGuard<'static, ()> {
        static CELLS: Mutex<()> = Mutex::new(());
        CELLS.lock().unwrap_or_else(|failed| failed.into_inner())
    }

    /// A script in a folder of its own, which counts its starts.
    pub(crate) struct StandIn(PathBuf, #[allow(dead_code)] MutexGuard<'static, ()>);

    impl StandIn {
        pub(crate) fn new(name: &str, script: &str) -> Self {
            let alone = alone();
            let dir =
                std::env::temp_dir().join(format!("x11-server-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let run = dir.join("run");
            let script = format!("#!/bin/sh\nd=${{0%/*}}; echo >> \"$d/started\"\n{script}\n");
            std::fs::write(&run, script).unwrap();
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir, alone)
        }
        /// A question outside that this answers, asked from inside a user
        /// namespace that maps a person's account alone.
        pub(crate) fn outside(&self) -> Outside {
            Outside {
                overflow_uid: 65534,
                uid_map: MINE.into(),
                systemd_run: self.0.join("run"),
                exe: "/a folder/this program".into(),
            }
        }
        pub(crate) fn wrote(&self, file: &str) -> String {
            std::fs::read_to_string(self.0.join(file)).unwrap_or_default()
        }
        pub(crate) fn started(&self) -> usize {
            self.wrote("started").len()
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::{ALL, MINE, StandIn, alone};
    use super::*;

    /// What `outside` says of a connection whose server reads as `here`, and
    /// how long that took.
    fn asked(outside: &Outside, here: u32) -> (Answer, Duration) {
        let (connection, _server) = UnixStream::pair().unwrap();
        let asked = Instant::now();
        let answer = outside.uid(&connection, here, asked + WITHIN);
        (answer, asked.elapsed())
    }

    /// The question is this host's: its overflow uid, this process's map, the
    /// service manager's own program by its absolute path, and this program.
    #[test]
    fn the_question_is_this_hosts_own() {
        let read = |path| std::fs::read_to_string(path).unwrap();
        assert_eq!(
            Outside::ours(),
            Outside {
                overflow_uid: read("/proc/sys/kernel/overflowuid").trim().parse().unwrap(),
                uid_map: read("/proc/self/uid_map"),
                systemd_run: "/usr/bin/systemd-run".into(),
                exe: std::env::current_exe().unwrap(),
            }
        );
    }

    /// The unit starts for a number that may stand for root, and says whose it
    /// is. For any other nothing starts.
    #[test]
    fn a_unit_starts_only_for_a_number_that_may_stand_for_root() {
        let run = StandIn::new("starts", "echo 0");
        assert_eq!(asked(&run.outside(), 65534).0, Answer::Uid(0));
        assert_eq!(run.started(), 1);
        for (here, uid_map) in [(1000, MINE), (1001, MINE), (65534, ALL), (65534, "")] {
            let outside = Outside {
                uid_map: uid_map.into(),
                ..run.outside()
            };
            let answer = asked(&outside, here).0;
            assert_eq!(answer, Answer::NotAsked, "{here} in {uid_map:?}");
        }
        assert_eq!(run.started(), 1, "a unit was started for one of them");
    }

    /// Only the overflow uid, and only in a namespace with no number for root,
    /// is asked about. Any other number is the account's own.
    #[test]
    fn only_a_number_that_may_stand_for_root_is_asked_about() {
        const MINE_AS_ROOT: &str = "         0       1000          1\n";
        const TWO: &str = "      1000       1000          1\n         0     100000      65536\n";
        for (uid, uid_map, asked) in [
            (65534, MINE, true),
            (65534, ALL, false),
            (65534, MINE_AS_ROOT, false),
            (65534, TWO, false),
            (65534, "", false),
            (1000, MINE, false),
            (1001, MINE, false),
            (4321, MINE, false),
        ] {
            let stands = stands_for_root(uid, 65534, uid_map);
            assert_eq!(stands, asked, "{uid} in {uid_map:?}");
        }
        assert!(stands_for_root(65533, 65533, MINE), "the host's own");
        assert!(!stands_for_root(65534, 65533, MINE));
    }

    #[test]
    fn an_answer_is_one_line_with_one_number() {
        assert_eq!(one_uid("0\n"), Some(0));
        assert_eq!(one_uid("1001\n"), Some(1001));
        for no in [
            "",
            "\n",
            "0",
            "0\n0\n",
            "0\n\n",
            " 0\n",
            "0 \n",
            "+0\n",
            "-0\n",
            "0x0\n",
            "uid 0\n",
            "root\n",
            "4294967296\n",
            "0\r\n",
        ] {
            assert_eq!(one_uid(no), None, "{no:?}");
        }
    }

    /// The program that is started is this one, outside, on the connection
    /// itself, collected whatever becomes of it, and it is given no
    /// environment but where the service manager is.
    #[test]
    fn the_unit_is_this_program_on_this_connection() {
        let run = StandIn::new(
            "argv",
            "for a in \"$@\"; do echo \"$a\"; done > \"$d/argv\"\n\
             tr '\\0' '\\n' < /proc/$$/environ > \"$d/env\"\n\
             readlink /proc/$$/fd/0 > \"$d/stdin\"\necho 0",
        );
        assert_eq!(asked(&run.outside(), 65534).0, Answer::Uid(0));
        assert_eq!(
            run.wrote("argv").lines().collect::<Vec<_>>(),
            [
                "--user",
                "--quiet",
                "--collect",
                "--wait",
                "--pipe",
                "--property=RuntimeMaxSec=1",
                "--",
                "/a folder/this program",
                "socket-peer-uid"
            ]
        );
        // SAFETY: geteuid reads our own credentials; it cannot fail.
        let me = unsafe { libc::geteuid() };
        assert_eq!(
            run.wrote("env"),
            format!("XDG_RUNTIME_DIR=/run/user/{me}\n")
        );
        assert!(
            run.wrote("stdin").starts_with("socket:["),
            "{}",
            run.wrote("stdin")
        );
    }

    /// Whatever else it does than say one number and succeed is no answer, and
    /// it is not said to be late.
    #[test]
    fn a_unit_that_fails_or_says_anything_else_is_no_answer() {
        for (name, script) in [
            ("nothing", "exit 0"),
            ("two-lines", "echo 0; echo 0"),
            ("no-end", "printf 0"),
            ("words", "echo root"),
            ("failed", "echo 0; exit 1"),
            ("killed", "echo 0; kill -9 $$"),
            ("endless", "while :; do echo 0; done"),
        ] {
            let run = StandIn::new(name, script);
            let (answer, took) = asked(&run.outside(), 65534);
            assert_eq!(answer, Answer::NotStarted, "{name}");
            assert!(took < WITHIN, "{name}: {took:?}");
        }
        // No such program, as on a host with no systemd.
        let _alone = alone();
        let none = Outside {
            overflow_uid: 65534,
            uid_map: MINE.into(),
            systemd_run: "/nowhere/systemd-run".into(),
            exe: "/nowhere".into(),
        };
        assert_eq!(asked(&none, 65534).0, Answer::NotStarted);
    }

    /// A unit that is late is ended and waited for when its time is over,
    /// whether it said its number or not, and the next question asks again.
    /// Once the time is over, none starts.
    #[test]
    fn a_unit_that_is_late_is_ended_in_time() {
        for (name, script) in [
            ("silent", "echo $$ > \"$d/pid\"; exec sleep 30"),
            (
                "said-and-stays",
                "echo $$ > \"$d/pid\"; echo 0; exec sleep 30",
            ),
        ] {
            let run = StandIn::new(name, script);
            let (answer, took) = asked(&run.outside(), 65534);
            assert_eq!(answer, Answer::Late, "{name}");
            assert!(
                took >= WITHIN - Duration::from_millis(50),
                "{name}: {took:?}"
            );
            assert!(
                took < WITHIN + Duration::from_millis(500),
                "{name}: {took:?}"
            );
            let pid = run.wrote("pid");
            let left = std::path::Path::new("/proc").join(pid.trim());
            assert!(
                !pid.trim().is_empty() && !left.exists(),
                "{name}: {left:?} is left"
            );
        }
        let run = StandIn::new("after", "echo 7");
        assert_eq!(asked(&run.outside(), 65534).0, Answer::Uid(7));
        // A program that is not there says whether starting it was tried.
        let nothing = Outside {
            systemd_run: run.outside().exe,
            ..run.outside()
        };
        let (connection, _server) = UnixStream::pair().unwrap();
        let at = |by| nothing.uid(&connection, 65534, by);
        assert_eq!(at(Instant::now() + WITHIN), Answer::NotStarted);
        assert_eq!(at(Instant::now()), Answer::Late, "started after its time");
    }

    /// Two questions at once ask one after the other.
    #[test]
    fn one_unit_runs_at_a_time() {
        let run = StandIn::new(
            "one",
            "mkdir \"$d/busy\" || echo two >> \"$d/two\"\n\
             sleep 0.1; rmdir \"$d/busy\"; echo 0",
        );
        std::thread::scope(|s| {
            let ask = || asked(&run.outside(), 65534).0;
            let asks: Vec<_> = (0..2).map(|_| s.spawn(ask)).collect();
            for ask in asks {
                assert_eq!(ask.join().unwrap(), Answer::Uid(0));
            }
        });
        assert_eq!((run.started(), run.wrote("two")), (2, String::new()));
    }

    /// What the unit prints: the account at the other end of a Unix socket,
    /// and nothing for what has none.
    #[test]
    fn the_unit_reads_a_connected_unix_socket_and_nothing_else() {
        // SAFETY: geteuid reads our own credentials; it cannot fail.
        let me = unsafe { libc::geteuid() };
        let (connection, _server) = UnixStream::pair().unwrap();
        assert_eq!(uid_behind(connection.as_fd()), Some(me));
        let tcp = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = std::net::TcpStream::connect(tcp.local_addr().unwrap()).unwrap();
        assert_eq!(uid_behind(client.as_fd()), None, "a TCP socket");
        let (pipe, _writer) = std::io::pipe().unwrap();
        assert_eq!(uid_behind(pipe.as_fd()), None, "a pipe");
        let alone = std::os::unix::net::UnixDatagram::unbound().unwrap();
        assert_eq!(uid_behind(alone.as_fd()), None, "no other end");
    }

    /// The verb is the whole command line, or it is not asked: with a word
    /// after it, or behind another, the line is the daemon's own to read.
    #[test]
    fn the_verb_is_the_whole_command_line() {
        let asked = |line: &str| is_the_query(line.split_whitespace().map(OsString::from));
        assert!(asked("socket-peer-uid"));
        for no in [
            "",
            "run",
            "socket-peer-uid run",
            "socket-peer-uid socket-peer-uid",
            "run socket-peer-uid",
            "socket-peer-uid=0",
            "Socket-peer-uid",
        ] {
            assert!(!asked(no), "{no:?}");
        }
    }

    /// The daemon answers the verb before it parses its command line, reads a
    /// config or opens a log.
    #[test]
    fn the_daemon_answers_the_verb_first() {
        let app = include_str!("../app.rs");
        let answers = app
            .find("roomlerd::indicator::answer_peer_uid_query()")
            .expect("the daemon answers it");
        for later in ["let cli = Cli::parse();", "    logging::init();"] {
            assert!(answers < app.find(later).expect(later), "{later}");
        }
    }
}
