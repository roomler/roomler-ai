// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379 — the Windows half of the recovery: on processes and a lock of the test's own,
//! and ([`on_the_real_installer`]) on Windows Installer itself, which GitHub's Windows
//! runner alone runs.

use super::*;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::CreateMutexW;

/// A program that runs until it is ended or its stdin is closed.
fn a_program(args: &[&str]) -> Child {
    Command::new(crate::appdirs::system32_tool("cmd.exe"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start cmd")
}

fn process(child: &Child) -> Process {
    open(child.id(), 0).expect("it runs").process("cmd.exe")
}

/// The number alone is not the process: one with another start time is left, the one
/// that is meant is ended with `taskkill`'s code, and one that is gone is gone.
#[test]
fn a_process_is_ended_only_as_the_one_that_is_meant() {
    let mut child = a_program(&["/d", "/q", "/k"]);
    let meant = process(&child);
    assert!(
        meant.line.as_deref().is_some_and(|l| l.contains("/q")),
        "{meant:?}"
    );
    let another = Process {
        created: meant.created - 1,
        ..meant.clone()
    };
    assert_eq!(end_one(&another), End::WasGone);
    assert!(child.try_wait().unwrap().is_none(), "it runs on");
    assert_eq!(end_one(&meant), End::Ended);
    assert_eq!(child.wait().unwrap().code(), Some(ENDED_BY_US as i32));
    assert_eq!(end_one(&meant), End::WasGone);
}

/// An end that Windows has taken, of a process that is still there some seconds later:
/// here one whose debugger has not let it go yet, as one is that waits for the system. It
/// goes once it may.
#[test]
fn a_process_that_is_slow_to_go_was_told_to_end() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::DEBUG_ONLY_THIS_PROCESS;
    // Windows ends what a thread debugs, and lets go of it, once that thread is over.
    let (ended, meant, mut child) = std::thread::spawn(|| {
        let child = Command::new(crate::appdirs::system32_tool("cmd.exe"))
            .args(["/d", "/q", "/k"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DEBUG_ONLY_THIS_PROCESS)
            .spawn()
            .expect("start cmd");
        let meant = process(&child);
        (end_one(&meant), meant, child)
    })
    .join()
    .unwrap();
    assert_eq!(ended, End::Told);
    let began = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(began.elapsed() < Duration::from_secs(60), "it stays");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(end_one(&meant), End::WasGone);
}

/// What a step has started is found by who started it.
#[test]
fn what_a_process_started_is_found() {
    let mut child = a_program(&["/d", "/q", "/c", "ping -n 300 127.0.0.1"]);
    let parent = process(&child);
    let began = std::time::Instant::now();
    let found = loop {
        let found = started_by(&parent, &snapshot().expect("the processes"));
        if found
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case("ping.exe"))
        {
            break found;
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "no ping: {found:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(found.iter().all(|p| p.pid != parent.pid), "{found:?}");
    // Its work counts as the work of the one that started it.
    let with = with_its_own(parent.clone(), &snapshot().expect("the processes"));
    let did: Vec<u32> = with.did.iter().map(|did| did.pid).collect();
    assert_eq!(did[0], parent.pid);
    assert!(found.iter().all(|p| did.contains(&p.pid)), "{did:?}");
    // One whose start could not be read has started nothing that is known.
    let not_known = Process {
        created: 0,
        ..parent.clone()
    };
    let all = snapshot().expect("the processes");
    assert_eq!(started_by(&not_known, &all), []);
    assert_eq!(end_one(&parent), End::Ended);
    for one in &found {
        assert!(!matches!(end_one(one), End::Not(_)), "{one:?}");
    }
    child.wait().unwrap();
}

/// The numbers of a process are its own: processor time and bytes grow with what it does,
/// and stand still for one that waits.
#[test]
fn what_a_process_has_done_is_read() {
    let ours = open(std::process::id(), 0).expect("this process");
    let before = ours.did().expect("its numbers");
    assert_eq!((before.pid, before.created), (ours.pid, ours.created));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x");
    std::fs::write(&file, vec![7u8; 2 << 20]).unwrap();
    assert_eq!(std::fs::read(&file).unwrap().len(), 2 << 20);
    let moved = ours.did().unwrap().moved - before.moved;
    assert!(moved >= 4 << 20, "{moved}");
    let began = std::time::Instant::now();
    while ours.did().unwrap().cpu < before.cpu + Duration::from_millis(200) {
        assert!(began.elapsed() < Duration::from_secs(60), "no time passed");
        std::hint::black_box((0..100_000u64).sum::<u64>());
    }

    let mut waits = a_program(&["/d", "/q", "/k"]);
    let it = open(waits.id(), 0).expect("it runs");
    let stands_still = (0..100).any(|_| {
        let then = it.process("cmd.exe");
        std::thread::sleep(Duration::from_millis(600));
        let look = Limits {
            look: Duration::from_millis(600),
            ..Limits::OF_AN_UPDATE
        };
        !then.did.is_empty() && !Done::between(&then, &it.process("cmd.exe")).is_work(&look)
    });
    assert!(stands_still, "{:?}", it.did());
    drop(waits.stdin.take());
    waits.wait().unwrap();
}

/// A client whose start could not be read makes no process one of its install's.
#[test]
fn an_install_has_the_processes_since_its_client_began() {
    let client = open(std::process::id(), 0);
    let began = client.as_ref().map(|client| client.created).unwrap();
    assert!(began > 0);
    assert_eq!(since(&client), began);
    let not_read = client.map(|client| Opened {
        created: 0,
        ..client
    });
    assert_eq!(since(&not_read), u64::MAX);
    assert_eq!(since(&Err(5)), u64::MAX);
}

/// The three answers of the lock, on one of the test's own: held while its owner lives,
/// there and not held once the owner is gone, and gone with the last handle. To look
/// takes it from nobody.
#[test]
fn a_lock_tells_who_is_at_work() {
    let name = format!("Local\\roomler-test-lock-{}", std::process::id());
    assert_eq!(lock_called(&name), Lock::Gone);
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name; the handle is closed below.
    let kept = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    assert!(!kept.is_null());
    assert_eq!(lock_called(&name), Lock::Left);

    let (taken, is_taken) = mpsc::channel();
    let (leave, may_leave) = mpsc::channel::<()>();
    let owner = std::thread::spawn(move || {
        // SAFETY: as above. This thread ends as the lock's owner, as a client that is
        // ended does.
        let own = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        // SAFETY: a live handle.
        unsafe { WaitForSingleObject(own, 10_000) };
        taken.send(()).unwrap();
        may_leave.recv().unwrap();
        // SAFETY: the handle of this thread.
        unsafe { CloseHandle(own) };
    });
    is_taken.recv().unwrap();
    assert_eq!(lock_called(&name), Lock::Held);
    assert_eq!(lock_called(&name), Lock::Held);
    leave.send(()).unwrap();
    owner.join().unwrap();
    assert_eq!(lock_called(&name), Lock::Left);
    assert_eq!(lock_called(&name), Lock::Left, "it was given back");
    // SAFETY: the handle made above.
    unsafe { CloseHandle(kept) };
    assert_eq!(lock_called(&name), Lock::Gone);
}

/// A package that cannot be asked for every step is started as the first time, and the
/// answer says so.
#[test]
fn a_run_says_how_it_was_started() {
    for (repeats, ran) in [(true, Again::EveryStep), (false, Again::AsBefore)] {
        let (asked, was_asked) = mpsc::channel();
        let package = Package {
            registered: Box::new(|| true),
            start: Box::new(move |how| {
                asked.send(how).unwrap();
                Ok(std::process::id())
            }),
            repeats,
        };
        let mut ours = Ours::by(std::process::id(), None, package, Limits::OF_AN_UPDATE);
        assert_eq!(ours.start_again(Again::EveryStep), Ok(ran));
        assert_eq!(was_asked.recv().unwrap(), ran);
        assert_eq!(ours.start_again(Again::AsBefore), Ok(Again::AsBefore));
    }
}

/// The clock goes, and the service of a per-user install does not run.
#[test]
fn the_host_reads_the_clock_and_the_service() {
    let package = || Package {
        registered: Box::new(|| false),
        start: Box::new(|_| anyhow::bail!("no install in a test")),
        repeats: false,
    };
    let mut child = a_program(&["/d", "/q", "/k"]);
    let of = |service| Ours::by(child.id(), service, package(), Limits::OF_AN_UPDATE);
    let mut per_user = of(None);
    let before = per_user.awake();
    per_user.pause(Duration::from_millis(60));
    assert!(per_user.awake() >= before + Duration::from_millis(40));
    assert!(!per_user.service_runs());
    // One that runs on every Windows, asked with the right to query alone.
    assert!(of(Some("EventLog")).service_runs());
    assert!(!of(Some("RoomlerNoSuchService")).service_runs());
    assert_eq!(per_user.run(Duration::ZERO), Run::AtWork);
    drop(child.stdin.take());
    assert_eq!(per_user.run(Duration::from_secs(60)), Run::Over(Some(0)));
    child.wait().unwrap();
}

/// A watcher that comes after its installer has ended says so, as it did before.
#[test]
fn an_installer_that_is_gone_is_gone() {
    // A number no process can have.
    let package = Package {
        registered: Box::new(|| false),
        start: Box::new(|_| anyhow::bail!("no install in a test")),
        repeats: false,
    };
    let ours = Ours::by(0x7FFF_FFFC, None, package, Limits::OF_AN_UPDATE);
    assert_eq!(ours.run.as_ref().err(), Some(&ERROR_INVALID_PARAMETER));
}

mod real {
    //! The recovery on Windows Installer itself, with three small installers
    //! (`agents/roomlerd/tests/stuck_install/`): "ours", whose library step waits or
    //! works as long as a file says, "program", which has a program for a step between two
    //! library steps, and "the other", which stands open at its first window.

    use super::*;
    use windows_sys::Win32::System::Threading::PROCESS_SUSPEND_RESUME;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BM_CLICK, FindWindowExW, FindWindowW, PostMessageW,
    };

    const LIMITS: Limits = Limits {
        away: Duration::from_secs(3),
        in_all: Duration::from_secs(30),
        look: Duration::from_secs(8),
        looks: 5,
        at_work: Duration::from_secs(60),
        others: Duration::from_secs(90),
        again: Duration::from_secs(120),
        poll: Duration::from_millis(500),
    };
    const OURS: &str = "{7B0C6A56-5D0F-4A7A-9C0C-2F5C0B7A5379}";
    const PROGRAM: &str = "{5E2F8A31-6B4D-4C19-8D7A-3F4E0B7A5379}";
    const OTHER: &str = "{3C1D2B47-7A1E-4D55-9B8E-6A1C0B7A5379}";
    const ASKS: &str = "Stuck install test asks";

    /// Where the two packages are. ⚠️ Nothing of this runs anywhere but on a runner
    /// that GitHub throws away: it ends the processes of the real Windows Installer.
    fn packages() -> PathBuf {
        let hosted = std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted");
        let dir = std::env::var_os("ROOMLERD_TEST_REAL_MSI").map(PathBuf::from);
        match dir {
            Some(dir) if hosted && dir.join("ours.msi").is_file() => dir,
            dir => panic!("not run: hosted runner {hosted}, packages {dir:?}"),
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn file(name: &str) -> PathBuf {
        let machine = std::env::var_os("ProgramData").expect("ProgramData");
        PathBuf::from(machine).join(format!("roomler-test-{name}"))
    }

    /// What a step does, and no run of it noted yet.
    fn step_does(who: &str, what: &str) {
        std::fs::write(file(&format!("{who}.txt")), what).unwrap();
        let _ = std::fs::remove_file(file(&format!("{who}.on")));
    }

    /// How long a step waits.
    fn step_waits(who: &str, secs: u64) {
        step_does(who, &secs.to_string());
    }

    /// The processes its library steps ran in.
    fn ran(who: &str) -> Vec<String> {
        let noted = std::fs::read_to_string(file(&format!("{who}.on")));
        noted
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn until(what: &str, secs: u64, mut is: impl FnMut() -> bool) {
        let began = std::time::Instant::now();
        while !is() {
            assert!(
                began.elapsed() < Duration::from_secs(secs),
                "{what}: not in {secs} s"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn is_registered(product: &str) -> bool {
        let key = format!(r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{product}");
        let reg = crate::appdirs::system32_tool("reg.exe");
        let out = Command::new(reg).args(["query", &key]).output().unwrap();
        out.status.success()
    }

    fn msiexec(args: &[&str]) -> Child {
        let msiexec = crate::appdirs::system32_tool("msiexec.exe");
        Command::new(msiexec).args(args).spawn().expect("msiexec")
    }

    fn ours(dir: &Path, log: &str, more: &[&str]) -> Child {
        silent(dir, "ours.msi", log, more)
    }

    fn silent(dir: &Path, msi: &str, log: &str, more: &[&str]) -> Child {
        let (msi, log) = (dir.join(msi), dir.join(log));
        let (msi, log) = (msi.display().to_string(), log.display().to_string());
        let mut args = vec!["/i", &msi, "/qn", "/norestart", "/l*v", &log];
        args.extend(more);
        msiexec(&args)
    }

    /// An installer of another program, open at its first window.
    struct Other(Child);

    impl Other {
        fn open(dir: &Path, row: &str) -> Self {
            step_waits("other", 0);
            let (msi, log) = (dir.join("other.msi"), dir.join(format!("{row}-other.log")));
            let (msi, log) = (msi.display().to_string(), log.display().to_string());
            let it = Self(msiexec(&["/i", &msi, "/l*v", &log]));
            until("the other installer's window", 60, || {
                !Self::window().is_null()
            });
            it
        }

        fn window() -> HANDLE {
            // SAFETY: a NUL-terminated title; no class.
            unsafe { FindWindowW(std::ptr::null(), wide(ASKS).as_ptr()) }
        }

        /// Its person goes on. The exit code it ends with.
        fn goes_on(&mut self) -> Option<i32> {
            // SAFETY: a window found by its title, and the first button in it.
            unsafe {
                let none = std::ptr::null_mut();
                let class = wide("Button");
                let button = FindWindowExW(Self::window(), none, class.as_ptr(), std::ptr::null());
                assert!(!button.is_null(), "no button");
                PostMessageW(button, BM_CLICK, 0, 0);
            }
            until("the other installer's end", 60, || {
                self.0.try_wait().unwrap().is_some()
            });
            self.0.wait().unwrap().code()
        }
    }

    /// Our install, with its step in the middle of a wait, as the watcher finds it.
    fn stuck(dir: &Path, row: &str, waits: u64) -> (Child, Ours) {
        in_its_step(dir, row, &waits.to_string())
    }

    /// Our install, in the middle of its step, which does that.
    fn in_its_step(dir: &Path, row: &str, what: &str) -> (Child, Ours) {
        step_does("ours", what);
        let client = ours(dir, &format!("{row}-1.log"), &[]);
        until("our step", 90, || !ran("ours").is_empty());
        let (to, log) = (dir.to_path_buf(), format!("{row}-2.log"));
        let package = Package {
            registered: Box::new(|| is_registered(OURS)),
            start: Box::new(move |how| {
                std::fs::write(file("ours.txt"), "0")?;
                Ok(ours(&to, &log, steps_of(how)).id())
            }),
            repeats: true,
        };
        let watched = Ours::by(client.id(), None, package, LIMITS);
        (client, watched)
    }

    fn steps_of(how: Again) -> &'static [&'static str] {
        match how {
            Again::AsBefore => &[],
            Again::EveryStep => &["REINSTALL=ALL"],
        }
    }

    fn recovered(row: &str, ours: &mut Ours) -> Recovered {
        assert_eq!(wait(ours, &LIMITS, &mut |_| {}), Run::AtWork, "{row}");
        let recovered = recover(ours, &LIMITS, &mut |_| {});
        println!("{row}: {recovered:?}");
        recovered
    }

    /// Nothing of a row is left for the next one.
    fn clean(dir: &Path) {
        for msi in ["ours.msi", "program.msi", "other.msi"] {
            let msi = dir.join(msi).display().to_string();
            let code = msiexec(&["/x", &msi, "/qn", "/norestart"])
                .wait()
                .unwrap()
                .code();
            assert!(matches!(code, Some(0 | 1605)), "{msi}: {code:?}");
        }
    }

    /// Stands for a hang inside Windows Installer's own process.
    fn suspend(process: &Process) {
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtSuspendProcess(process: HANDLE) -> i32;
        }
        allow_to_end_the_systems();
        let opened = open(process.pid, PROCESS_SUSPEND_RESUME).expect("the installer's process");
        // SAFETY: a live handle with that right.
        let status = unsafe { NtSuspendProcess(opened.handle.as_raw_handle()) };
        assert!(status >= 0, "{status:#x}");
    }

    /// The answers that no scripted computer can prove: what Windows Installer does when
    /// that is ended which the recovery ends, and how a step of it at work looks.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "plain: read in the log of a CI step (root clippy.toml, #3938)"
    )]
    #[ignore = "ends the real Windows Installer's processes: GitHub's Windows runner alone"]
    fn on_the_real_installer() {
        let dir = packages();
        // What each look saw is in the log alone, and the limits are judged by it.
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .try_init();
        clean(&dir);

        // A library step hangs while another program's installer is open.
        let row = "a-step";
        let (mut client, mut ours) = stuck(&dir, row, 7200);
        // Opened after our client began: its window's helper is none of ours by its
        // command line alone.
        let mut other = Other::open(&dir, row);
        let own = installers_process().expect("the installer's process");
        let it = recovered(row, &mut ours);
        assert_eq!(it.came, Came::To(Run::Over(Some(0))), "{row}");
        assert!(
            it.story.iter().any(|s| s.contains("was cut short")),
            "{it:?}"
        );
        assert!(
            it.story.iter().any(|s| s.contains("with every step")),
            "{it:?}"
        );
        assert!(is_registered(OURS), "{row}");
        assert_eq!(ran("ours").len(), 2, "its step ran again");
        let now = installers_process().expect("the installer's process");
        assert_eq!(
            (now.pid, now.created),
            (own.pid, own.created),
            "it was not ended"
        );
        assert_eq!(other.goes_on(), Some(0), "the other one is of use");
        assert!(is_registered(OTHER), "{row}");
        let _ = client.wait();
        clean(&dir);

        // Ours goes on by itself once its client is gone, and is not run again.
        let row = "b-alone";
        let (mut client, mut ours) = stuck(&dir, row, 9);
        let it = recovered(row, &mut ours);
        assert_eq!(it.came, Came::ThroughAlone, "{row}");
        assert!(is_registered(OURS), "{row}");
        assert_eq!(ran("ours").len(), 1, "once");
        let _ = client.wait();
        clean(&dir);

        // Its step is slow and not stuck: it reads and writes a file for three looks, in
        // one and the same process. It is not ended, and comes to its own end.
        // ⚠️ With a look of 8 s it has to move 140 KB in each, and moves 64 KB twenty times
        // a second: only a runner whose disk stands still for 8 s would end it.
        let row = "b-slow";
        let (mut client, mut ours) = in_its_step(&dir, row, "27 at work");
        let it = recovered(row, &mut ours);
        assert_eq!(it.came, Came::ThroughAlone, "{row}");
        assert!(
            it.story.iter().any(|s| s.contains("still at work")),
            "{it:?}"
        );
        assert!(!it.story.iter().any(|s| s.contains("cut short")), "{it:?}");
        assert!(is_registered(OURS), "{row}");
        assert_eq!(ran("ours").len(), 1, "once");
        let _ = client.wait();
        clean(&dir);

        // Another program's install is at work: our client is gone, its is not.
        let row = "c-theirs";
        step_waits("other", 25);
        let msi = dir.join("other.msi").display().to_string();
        let mut theirs = msiexec(&["/i", &msi, "/qn", "/norestart"]);
        until("the other's install", 60, || {
            lock_called(INSTALLERS_LOCK) == Lock::Held
        });
        step_waits("ours", 0);
        let mut client = a_program(&["/d", "/q", "/k"]);
        let to = dir.clone();
        let package = Package {
            registered: Box::new(|| is_registered(OURS)),
            start: Box::new(move |_| Ok(super::real::ours(&to, "c-theirs-2.log", &[]).id())),
            repeats: true,
        };
        let mut ours = Ours::by(client.id(), None, package, LIMITS);
        let it = recovered(row, &mut ours);
        assert_eq!(it.came, Came::To(Run::Over(Some(0))), "{row}");
        assert!(
            it.story
                .iter()
                .any(|s| s.contains("nothing of it was ended")),
            "{it:?}"
        );
        assert_eq!(theirs.wait().unwrap().code(), Some(0), "it was not ended");
        let _ = client.wait();
        clean(&dir);

        // Windows Installer's own process hangs, and so the step before the last does
        // not help.
        let row = "d-itself";
        let (mut client, mut ours) = stuck(&dir, row, 7200);
        let own = installers_process().expect("the installer's process");
        suspend(&own);
        let it = recovered(row, &mut ours);
        assert_eq!(it.came, Came::To(Run::Over(Some(0))), "{row}");
        assert!(
            it.story.iter().any(|s| s.contains("its process was ended")),
            "{it:?}"
        );
        assert!(is_registered(OURS), "{row}");
        let _ = client.wait();
        clean(&dir);

        // A program of ours hangs, with a library step before it and one after it. The
        // program alone is ended. What Windows does with the helper of the library steps
        // meanwhile, and with the install after it, is printed: no document says it.
        let row = "e-program";
        for (who, waits) in [("before", 0), ("program", 7200), ("after", 0)] {
            step_waits(who, waits);
        }
        let mut client = silent(&dir, "program.msi", "e-program-1.log", &[]);
        until("our program", 90, || !ran("program").is_empty());
        let helper: u32 = ran("before")[0].parse().expect("a process number");
        // Kept open, so that its end can be read and its number stays its own.
        let helper = open(helper, 0);
        let helper_stands = || helper.as_ref().map(|helper| !helper.is_over());
        println!(
            "{row}: the helper of the step before stands beside it: {:?}",
            helper_stands()
        );
        let to = dir.clone();
        let package = Package {
            registered: Box::new(|| is_registered(PROGRAM)),
            start: Box::new(move |how| {
                println!(
                    "e-program: the first try is over. Registered: {}. Before it ran in {:?}, the \
                     program in {:?}, after it in {:?}; now {how:?}",
                    is_registered(PROGRAM),
                    ran("before"),
                    ran("program"),
                    ran("after"),
                );
                std::fs::write(file("program.txt"), "0")?;
                Ok(silent(&to, "program.msi", "e-program-2.log", steps_of(how)).id())
            }),
            repeats: true,
        };
        let mut ours = Ours::by(client.id(), None, package, LIMITS);
        let steps = ours.steps().expect("its steps");
        println!("{row}: its steps: {steps:?}");
        let it = recovered(row, &mut ours);
        let ends = helper.as_ref().map(|helper| helper.run(Duration::ZERO));
        println!("{row}: the helper of the step before: {ends:?}");
        // What this ended, and nothing else: the record has every end.
        let cut = it.story.iter().filter(|s| s.contains("that hung"));
        let cut: Vec<&String> = cut.collect();
        assert_eq!(cut.len(), 1, "{it:?}");
        assert!(cut[0].contains("program.exe"), "{it:?}");
        assert!(
            !it.story.iter().any(|s| s.contains("itself hung")),
            "{it:?}"
        );
        // And in the end the package is in, with all three steps.
        assert_eq!(it.came, Came::To(Run::Over(Some(0))), "{row}");
        assert!(is_registered(PROGRAM), "{row}");
        assert_eq!(ran("program").len(), 2, "it ran again");
        assert!(!ran("after").is_empty(), "{row}");
        let _ = client.wait();
        clean(&dir);
    }
}
