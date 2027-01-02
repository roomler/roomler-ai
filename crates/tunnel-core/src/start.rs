// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The starts of the system's own programs: `powershell` and `netsh` on
//! Windows, the likes of `iptables` and `resolvectl` on Linux.
//!
//! Our program never waits for another program that has a file open. So on
//! Windows each is named by its full path and started with its file kept open
//! (`roomler_no_wait`), in a console of its own with no window, whatever console
//! this process has: a console program started from a process with none opens one
//! on the signed-in person's screen (#5098, FR-169). A start that did not get the
//! file is an error like any other of a start, and nothing ran.
//!
//! A Mac's overlay starts none this way and has [`Step`] and [`Again`] alone.

#[cfg(any(windows, target_os = "linux"))]
use std::io::Result;
#[cfg(any(windows, target_os = "linux"))]
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// The system's program `name` as a command, for `output_kept` or, on Windows,
/// `spawn_kept`.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn system_command(name: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let program = roomler_no_wait::windows_tool(&format!("{name}.exe"));
        let mut command = Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    Command::new(name)
}

/// `Command::output` of a [`system_command`].
#[cfg(any(target_os = "linux", all(windows, any(feature = "overlay", test))))]
pub(crate) fn output_kept(command: &mut Command) -> Result<Output> {
    #[cfg(test)]
    if let Some(answer) = stand_in(command) {
        return answer;
    }
    #[cfg(windows)]
    return roomler_no_wait::output_kept(command, roomler_no_wait::Deadline::for_a_start());
    #[cfg(not(windows))]
    command.output()
}

/// What became of a step that a program of the system does. A step whose program
/// was not started has not happened: what it was to do is still to do, and what it
/// was to undo is still there.
#[cfg(feature = "overlay")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Its program ran and left with 0.
    Done,
    /// Its program ran and left with something else, or the process ends.
    Refused,
    /// Its program was not started yet: another program has its file open, or a
    /// step of the start before is still at work.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    NotStarted,
    /// Its program does not start, for another reason. The next try may go no
    /// better, so it is told as a failure.
    #[cfg_attr(not(windows), allow(dead_code))]
    CannotStart,
}

#[cfg(feature = "overlay")]
impl Step {
    /// Whether nothing has happened, so that it is still to be made.
    pub(crate) fn is_due(self) -> bool {
        matches!(self, Self::NotStarted | Self::CannotStart)
    }

    /// The most between two tries of a DNS change that ended like this. Until it is
    /// made names go where they should not, so the one that waits for a file is
    /// tried often.
    pub(crate) fn dns_waits(self) -> Duration {
        match self {
            Self::CannotStart => Again::MOST,
            _ => Duration::from_secs(30),
        }
    }
}

/// When a step that was not started is tried again: 5 s later, then after twice as
/// long each time.
#[derive(Debug, Clone, Default)]
pub(crate) struct Again {
    at: Option<Instant>,
    wait: Duration,
    #[cfg(any(feature = "overlay", test))]
    said: bool,
}

impl Again {
    const FIRST: Duration = Duration::from_secs(5);
    /// The most between two tries.
    pub(crate) const MOST: Duration = Duration::from_secs(5 * 60);

    #[cfg(any(feature = "overlay", test))]
    pub(crate) fn due(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| now >= at)
    }

    /// It was not started at `now`. Returns how long the next try waits, `most` at
    /// most.
    pub(crate) fn not_started(&mut self, now: Instant, most: Duration) -> Duration {
        self.wait = (self.wait * 2).clamp(Self::FIRST, most);
        self.at = Some(now + self.wait);
        self.wait
    }

    /// Whether nobody has asked this since the step ran last: it is said once that a
    /// step is tried again, not at each try.
    #[cfg(any(feature = "overlay", test))]
    pub(crate) fn first(&mut self) -> bool {
        !std::mem::replace(&mut self.said, true)
    }

    /// It ran. Returns whether it had been said that it was still to be made.
    #[cfg(any(feature = "overlay", test))]
    pub(crate) fn over(&mut self) -> bool {
        std::mem::take(self).said
    }
}

/// A test's stand-in for the system's programs: it is given each command and says
/// what comes of it, and nothing of the system runs.
#[cfg(all(test, any(windows, target_os = "linux")))]
pub(crate) type StandIn = std::sync::Arc<dyn Fn(&Command) -> Result<Output> + Send + Sync>;

#[cfg(all(test, any(windows, target_os = "linux")))]
tokio::task_local! {
    pub(crate) static STAND_IN: StandIn;
    /// How long each wait of a [`for_a_thread`] is in a test, whatever it asks for.
    #[cfg(windows)]
    pub(crate) static WAITS: Duration;
}

/// What the test's stand-in says of `command`, where one is there.
#[cfg(all(test, any(windows, target_os = "linux")))]
pub(crate) fn stand_in(command: &Command) -> Option<Result<Output>> {
    let stand_in = STAND_IN.try_with(Clone::clone).ok()?;
    Some(stand_in(command))
}

/// `tokio::task::spawn_blocking`, for work that starts a program of the system. A
/// test's stand-in goes with it.
#[cfg(feature = "overlay")]
pub(crate) fn blocking<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    #[cfg(all(test, any(windows, target_os = "linux")))]
    if let Ok(stand_in) = STAND_IN.try_with(Clone::clone) {
        return tokio::task::spawn_blocking(move || STAND_IN.sync_scope(stand_in, work));
    }
    tokio::task::spawn_blocking(work)
}

/// `tokio::spawn`, for work that starts a program of the system. A test's stand-in goes
/// with it.
#[cfg(feature = "overlay")]
pub(crate) fn spawned<R: Send + 'static>(
    work: impl Future<Output = R> + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    #[cfg(all(test, any(windows, target_os = "linux")))]
    if let Ok(stand_in) = STAND_IN.try_with(Clone::clone) {
        return tokio::spawn(STAND_IN.scope(stand_in, work));
    }
    tokio::spawn(work)
}

/// `work` that tries again what was not started, for a thread of its own. It is given
/// what that thread is told, and how it waits between two tries. A test's stand-in goes
/// with it, and so does the test's log; `None` is there where that test lets none run
/// ([`WAITS`]).
#[cfg(windows)]
pub(crate) fn for_a_thread<T: 'static>(
    work: impl FnOnce(T, &dyn Fn(Duration)) + Send + 'static,
) -> Option<Box<dyn FnOnce(T) + Send>> {
    #[cfg(test)]
    if let Ok(stand_in) = STAND_IN.try_with(Clone::clone) {
        let each = WAITS.try_with(|each| *each).ok()?;
        let log = tracing::dispatcher::get_default(Clone::clone);
        return Some(Box::new(move |told| {
            let _log = roomler_log_capture::set_dispatch(&log);
            WAITS.sync_scope(each, || {
                STAND_IN.sync_scope(stand_in, || work(told, &|_| std::thread::sleep(each)));
            });
        }));
    }
    Some(Box::new(move |told| work(told, &std::thread::sleep)))
}

/// [`for_a_thread`] on that thread, called `name`. Returns whether it runs. In a test
/// only beside a stand-in: it would start the system's own programs.
#[cfg(windows)]
pub(crate) fn later(name: &str, work: impl FnOnce(&dyn Fn(Duration)) + Send + 'static) -> bool {
    #[cfg(test)]
    if STAND_IN.try_with(|_| ()).is_err() {
        return false;
    }
    let thread = std::thread::Builder::new().name(name.into());
    let work = for_a_thread(|(), waits| work(waits));
    work.is_some_and(|work| thread.spawn(|| work(())).is_ok())
}

/// How long a wait for `asked` is that is not one of [`for_a_thread`]'s own: in a test
/// [`WAITS`] too.
#[cfg(windows)]
pub(crate) fn a_wait(asked: Duration) -> Duration {
    #[cfg(test)]
    if let Ok(each) = WAITS.try_with(|each| *each) {
        return each;
    }
    asked
}

/// `Command::output` of a [`system_command`], whose file is asked for for `asks`.
#[cfg(windows)]
pub(crate) fn output_kept_within(command: &mut Command, asks: Duration) -> Result<Output> {
    #[cfg(test)]
    if let Some(answer) = stand_in(command) {
        return answer;
    }
    roomler_no_wait::output_kept(command, roomler_no_wait::Deadline::after(asks))
}

/// [`output_kept_within`] of a program that may never end. At `most` it is ended, its
/// end is waited for, and that is an error of the kind `TimedOut`.
#[cfg(windows)]
pub(crate) fn output_ended_within(
    command: &mut Command,
    asks: Duration,
    most: Duration,
) -> Result<Output> {
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
    use std::process::Stdio;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
    #[cfg(test)]
    if let Some(answer) = stand_in(command) {
        return answer;
    }
    let command = command.stdin(Stdio::null());
    let mut child = roomler_no_wait::spawn_kept(
        command.stdout(Stdio::piped()).stderr(Stdio::piped()),
        roomler_no_wait::Deadline::after(asks),
    )?;
    // What it writes is read while it runs, so its end is another thread's to see to.
    let most = u32::try_from(most.as_millis()).unwrap_or(u32::MAX - 1);
    let ends = child.as_handle().try_clone_to_owned().and_then(|program| {
        std::thread::Builder::new()
            .name("roomler-program-end".into())
            .spawn(move || {
                let program = program.as_raw_handle();
                // SAFETY: a handle of this thread's own, open until it ends.
                unsafe {
                    let late = WaitForSingleObject(program, most) == WAIT_TIMEOUT;
                    late && TerminateProcess(program, 1) != 0
                }
            })
    });
    let ends = match ends {
        Ok(ends) => ends,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let ended = child.wait_with_output();
    if ends.join().unwrap_or(false) {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    ended
}

/// `Command::spawn` of a [`system_command`].
#[cfg(all(feature = "overlay", windows))]
pub(crate) fn spawn_kept(command: &mut Command) -> Result<std::process::Child> {
    roomler_no_wait::spawn_kept(command, roomler_no_wait::Deadline::for_a_start())
}

/// `run`, again for as long as another program has a file open that it starts with,
/// and `ends` does not say that the process ends. Each `run` asks for some time
/// itself. `held` is told of the first one that did not get its file. Returns what
/// became of the last.
#[cfg(all(feature = "overlay", windows))]
pub(crate) fn until_it_runs(
    mut run: impl FnMut() -> Result<()>,
    ends: impl Fn() -> bool,
    held: impl FnOnce(&std::io::Error),
) -> Result<()> {
    let mut held = Some(held);
    loop {
        match run() {
            Err(e) if roomler_no_wait::is_held(&e) && !ends() => {
                if let Some(say) = held.take() {
                    say(&e);
                }
            }
            last => return last,
        }
    }
}

/// Stand-ins for the system's programs, for the tests of the callers.
#[cfg(all(test, feature = "overlay", any(windows, target_os = "linux")))]
pub(crate) mod stand_ins {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What a program is called with, one line each.
    pub(crate) type Asked = Arc<Mutex<Vec<String>>>;

    fn heard(asked: &Asked, command: &Command) {
        let args = command.get_args().map(|a| a.to_string_lossy());
        let line = args.collect::<Vec<_>>().join(" ");
        asked.lock().unwrap().push(line);
    }

    /// What each of them answers is `answer`'s.
    fn answers(
        answer: impl Fn(usize) -> Result<Output> + Send + Sync + 'static,
    ) -> (StandIn, Asked) {
        let asked = Asked::default();
        let theirs = asked.clone();
        let stand_in: StandIn = Arc::new(move |command| {
            heard(&theirs, command);
            let nth = theirs.lock().unwrap().len();
            answer(nth)
        });
        (stand_in, asked)
    }

    fn ran() -> Result<Output> {
        Ok(Output {
            status: Default::default(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }

    /// None of them is started: another program has their files.
    #[cfg(windows)]
    pub(crate) fn none_starts() -> (StandIn, Asked) {
        answers(|_| Err(roomler_no_wait::Held.into()))
    }

    /// None of them is there.
    #[cfg(windows)]
    pub(crate) fn none_is_there() -> (StandIn, Asked) {
        answers(|_| Err(std::io::ErrorKind::NotFound.into()))
    }

    /// Another program has their files for the first `held` calls.
    #[cfg(windows)]
    pub(crate) fn held_for(held: usize) -> (StandIn, Asked) {
        answers(move |nth| {
            if nth <= held {
                Err(roomler_no_wait::Held.into())
            } else {
                ran()
            }
        })
    }

    /// The first of them fail, each because its file is in use (`true`) or because it
    /// is not there. The others run.
    #[cfg(windows)]
    pub(crate) fn fails_with(in_use: &'static [bool]) -> (StandIn, Asked) {
        answers(|nth| match in_use.get(nth - 1) {
            Some(true) => Err(roomler_no_wait::Held.into()),
            Some(false) => Err(std::io::ErrorKind::NotFound.into()),
            None => ran(),
        })
    }

    /// Each of them runs and leaves with 0.
    pub(crate) fn each_runs() -> (StandIn, Asked) {
        answers(|_| ran())
    }
}

#[cfg(test)]
mod again_tests {
    use super::Again;
    use std::time::{Duration, Instant};

    #[test]
    fn a_step_not_started_is_due_again_soon_and_then_less_often() {
        let now = Instant::now();
        let mut again = Again::default();
        assert!(again.due(now), "the first try is due at once");
        let mut waits = |most: Duration, tries: usize| -> Vec<u64> {
            let next = || again.not_started(now, most).as_secs();
            std::iter::repeat_with(next).take(tries).collect()
        };
        assert_eq!(waits(Again::MOST, 8), [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(waits(Duration::from_secs(30), 2), [30, 30], "from now on");
        assert!(!again.due(now + Duration::from_secs(29)));
        assert!(again.due(now + Duration::from_secs(30)));
        assert!(again.first() && !again.first(), "said once");
        assert!(again.over() && !again.over(), "and once that it is over");
        assert!(again.due(now) && again.first());
        assert_eq!(again.not_started(now, Again::MOST).as_secs(), 5);
    }

    /// A DNS change that waits for a file is tried twice a minute at least. One
    /// whose program is not there is not.
    #[cfg(feature = "overlay")]
    #[test]
    fn a_dns_change_that_waits_for_a_file_is_tried_often() {
        use super::Step;
        for (step, due, waits) in [
            (Step::NotStarted, true, [5, 10, 20, 30, 30]),
            (Step::CannotStart, true, [5, 10, 20, 40, 80]),
            (Step::Refused, false, [5, 10, 20, 30, 30]),
        ] {
            assert_eq!(step.is_due(), due, "{step:?}");
            let mut again = Again::default();
            let next = || again.not_started(Instant::now(), step.dns_waits());
            let got: Vec<u64> = std::iter::repeat_with(next)
                .take(5)
                .map(|wait| wait.as_secs())
                .collect();
            assert_eq!(got, waits, "{step:?}");
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_program_of_windows_is_named_by_its_full_path() {
        for (name, file) in [
            ("netsh", r"System32\netsh.exe"),
            (
                "powershell",
                r"System32\WindowsPowerShell\v1.0\powershell.exe",
            ),
        ] {
            let program = std::path::PathBuf::from(system_command(name).get_program());
            assert!(program.is_absolute() && program.is_file(), "{program:?}");
            let said = program.to_string_lossy().to_lowercase();
            assert!(said.ends_with(&file.to_lowercase()), "{said}");
        }
    }

    #[test]
    fn a_program_in_use_is_not_waited_for() {
        use roomler_no_wait::test_support::{Holder, Kind, done_beside};
        let dir = std::env::temp_dir().join(format!("roomler-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let copy = dir.join("hostname.exe");
        std::fs::copy(roomler_no_wait::windows_tool("hostname.exe"), &copy).expect("a copy");
        let later = std::time::Duration::from_secs(5);
        let holder = Holder::of(&copy, Kind::Batch);
        let at = copy.clone();
        let done = done_beside(Some(&holder), later, move || {
            output_kept(&mut Command::new(at)).map(drop)
        });
        let e = done.expect("it waited").expect_err("it is in use");
        assert!(roomler_no_wait::is_held(&e), "{e}");
        drop(holder);
        let out = output_kept(&mut Command::new(&copy)).expect("it is free");
        assert!(out.status.success() && !out.stdout.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program that never ends is ended at the bound, and is gone when the call comes
    /// back. One that ends by itself says what it says, more than a pipe holds too.
    #[test]
    fn a_program_that_never_ends_is_ended() {
        let asks = Duration::from_secs(20);
        let run = |name: &str, args: &[&str], most: Duration| {
            let mut command = Command::new(roomler_no_wait::windows_tool(name));
            output_ended_within(command.args(args), asks, most)
        };
        let from = Instant::now();
        let never = run(
            "ping.exe",
            &["-t", "-w", "50", "127.0.0.1"],
            Duration::from_millis(500),
        );
        assert_eq!(never.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(from.elapsed() >= Duration::from_millis(500));
        assert!(from.elapsed() < Duration::from_secs(20), "{from:?}");

        let most = Duration::from_secs(60);
        let much = run(
            "cmd.exe",
            &["/c", "for /l %i in (1,1,2000) do @echo %i"],
            most,
        );
        let much = much.expect("it ended by itself");
        assert!(much.status.success() && much.stdout.len() > 8 * 1024);
        let refused = run("cmd.exe", &["/c", "exit 7"], most);
        assert_eq!(refused.expect("it ran").status.code(), Some(7));
    }

    /// A call with a limit of its own asks for that long, not for the start's own time.
    #[test]
    fn a_call_asks_for_its_program_as_long_as_it_says() {
        use roomler_no_wait::test_support::{Holder, Kind};
        let dir = std::env::temp_dir().join(format!("roomler-asks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let copy = dir.join("hostname.exe");
        std::fs::copy(roomler_no_wait::windows_tool("hostname.exe"), &copy).expect("a copy");
        let holder = Holder::of(&copy, Kind::Batch);
        let lets_go = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            drop(holder);
        });
        let asks = std::time::Duration::from_secs(20);
        let out = output_kept_within(&mut Command::new(&copy), asks);
        lets_go.join().expect("it let go");
        assert!(out.expect("it came free in that time").status.success());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "overlay")]
    #[test]
    fn a_run_goes_again_only_while_its_file_is_in_use() {
        let held = || Err(roomler_no_wait::Held.into());
        let other = || Err(std::io::ErrorKind::NotFound.into());
        for (answers, ends_after, runs, said, ok) in [
            (vec![Ok(())], 9, 1, 0, true),
            (vec![held(), held(), Ok(())], 9, 3, 1, true),
            (vec![held(), other(), Ok(())], 9, 2, 1, false),
            (vec![held(), held(), held(), Ok(())], 2, 2, 1, false),
            (vec![held(), Ok(())], 1, 1, 0, false),
        ] {
            let ran = std::cell::Cell::new(0);
            let mut told = 0;
            let mut answers = answers.into_iter();
            let last = until_it_runs(
                || {
                    ran.set(ran.get() + 1);
                    answers.next().expect("no run after the last")
                },
                || ran.get() >= ends_after,
                |_| told += 1,
            );
            assert_eq!((ran.get(), told), (runs, said));
            assert_eq!(last.is_ok(), ok, "the last one's answer");
        }
    }
}
