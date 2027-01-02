// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
use super::*;

/// What the service writes is what the daemon reads, and nobody is no word at all.
#[test]
fn a_word_is_read_back_as_it_was_written() {
    let one = Leaving {
        pid: 4711,
        born: 133_801_234_567_890_123,
    };
    let two = Leaving { pid: 9, born: 1 };
    assert_eq!(word(&[]), None);
    assert_eq!(word(&[one]).as_deref(), Some("4711:133801234567890123"));
    assert_eq!(read(&word(&[one]).unwrap()), Some(vec![one]));
    assert_eq!(read(&word(&[one, two]).unwrap()), Some(vec![one, two]));
    // A third is not named: the two oldest are, and one of them has the adapter.
    assert_eq!(word(&[one, two, one]), word(&[one, two]));
    assert_eq!(name(), "ROOMLERD_LEAVING");
}

/// A word that nobody wrote holds nothing up: the mesh starts at once, as with none.
#[tokio::test]
async fn a_word_that_is_not_understood_holds_nothing_up() {
    for word in [
        "",
        "4711",
        "4711:",
        ":1",
        "4711:1,",
        "-4711:1",
        "+4711:1",
        "4711: 1",
        "4711:1:1",
        "4294967296:1",
        "1:1,2:2,3:3",
        "nobody",
    ] {
        assert_eq!(read(word), None, "{word:?}");
        let gate = Gate::told(word);
        assert!(gate.is_open(), "{word:?}");
        gate.opened().await;
    }
}

/// A gate says who it waits for, and opens for everyone who waits once the last is gone.
#[tokio::test]
async fn a_gate_opens_when_the_last_is_gone() {
    let (holder, gate) = Gate::held(vec![1, 2]);
    let waits: Vec<_> = (0..3)
        .map(|_| {
            let gate = gate.clone();
            tokio::spawn(async move { gate.opened().await })
        })
        .collect();
    let named = |gate: &Gate| gate.waiting().map(|w| w.pids);
    assert_eq!(named(&gate), Some(vec![1, 2]));
    holder.still_there(vec![2]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(named(&gate), Some(vec![2]));
    assert!(waits.iter().all(|w| !w.is_finished()));
    holder.still_there(Vec::new());
    for wait in waits {
        wait.await.unwrap();
    }
    assert!(gate.is_open());
}

/// Whoever was to open it is no more: it is open.
#[tokio::test]
async fn a_gate_that_nobody_holds_is_open() {
    let (holder, gate) = Gate::held(vec![1]);
    assert!(!gate.is_open());
    drop(holder);
    assert!(gate.is_open());
    gate.opened().await;
    let open = Gate::open();
    assert!(open.is_open());
    open.opened().await;
}

/// A gate is shut for five minutes at most. Whoever waits goes on then, and whoever comes
/// later does not wait. The state still names who is there, until they are gone.
#[tokio::test(start_paused = true)]
async fn a_gate_is_not_shut_for_ever() {
    assert_eq!(AT_MOST, Duration::from_secs(300));
    let (holder, gate) = Gate::held(vec![4711]);
    let began = Instant::now();
    let nearly = tokio::time::timeout(AT_MOST - Duration::from_secs(1), gate.opened());
    assert!(nearly.await.is_err(), "open too early");
    assert!(!gate.is_open());
    let opens = tokio::time::timeout(Duration::from_secs(60), gate.opened());
    opens.await.expect("still shut after a minute more");
    let took = began.elapsed().as_secs();
    assert!((300..=301).contains(&took), "{took} s");
    assert!(gate.is_open());
    // One who comes now.
    let later = Instant::now();
    gate.clone().opened().await;
    assert_eq!(later.elapsed(), Duration::ZERO);

    let still = gate.waiting().expect("it is still there");
    assert_eq!(still.pids, [4711]);
    assert!(still.so_far >= AT_MOST);
    let goes = tokio::time::timeout(60 * AT_MOST, gate.gone());
    assert!(goes.await.is_err(), "it is not gone");
    holder.still_there(Vec::new());
    gate.gone().await;
    assert_eq!(gate.waiting(), None);
}

/// A line as the wait begins, one after a minute, one when it was long enough, one after
/// ten minutes, and then one an hour, and one when the old process is gone, which says that
/// the mesh starts only where it had waited until then. An open gate is no line at all.
#[test]
fn a_long_wait_is_a_few_lines_in_the_log() {
    let said = |cell: &mut dyn FnMut(&tokio::runtime::Runtime)| {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone()).finish();
        let mut paused = tokio::runtime::Builder::new_current_thread();
        let paused = paused.enable_all().start_paused(true).build().unwrap();
        roomler_log_capture::with_default(subscriber, || cell(&paused));
        let text = log.text();
        let has = |what: &str| text.matches(what).count();
        [
            has("the mesh waits: "),
            has("the mesh still waits"),
            has("the mesh waits for it no longer"),
            has("has still not ended"),
            has("is gone; the mesh starts"),
            has("is gone at last"),
        ]
    };
    let minutes = |n: u64| Duration::from_secs(60 * n);
    for (after, all) in [
        (minutes(0), [1, 0, 0, 0, 1, 0]),
        (minutes(2), [1, 1, 0, 0, 1, 0]),
        (minutes(6), [1, 1, 1, 0, 0, 1]),
        (minutes(11), [1, 1, 1, 1, 0, 1]),
        (minutes(135), [1, 1, 1, 3, 0, 1]),
    ] {
        let lines = said(&mut |on| {
            on.block_on(async {
                let (holder, gate) = Gate::held(vec![4711]);
                let tells = tokio::spawn(gate.tell());
                tokio::task::yield_now().await;
                tokio::time::sleep(after).await;
                holder.still_there(Vec::new());
                tells.await.unwrap();
            });
        });
        assert_eq!(lines, all, "after {after:?}");
    }
    assert_eq!(said(&mut |on| on.block_on(Gate::open().tell())), [0; 6]);
}

/// The word is out of the environment before anything reads or inherits it. This process's
/// gate has it where it counts, and nowhere else: a word in the environment of a person's
/// worker keeps nothing waiting, whoever it names. Each case is a process of its own: the
/// environment and the gate are the process's.
#[test]
fn the_word_is_taken_out_of_the_environment() {
    const HERE: &str = "leaving::tests::the_word_is_taken_out_of_the_environment";
    const COUNTS: &str = "TEST_LEAVING_COUNTS";
    const SHUT: &str = "TEST_LEAVING_SHUT";
    if let Some(counts) = std::env::var_os(COUNTS) {
        let counts = counts == "true";
        let told = std::env::var_os(name()).is_some();
        take_word(counts);
        assert_eq!(std::env::var_os(name()), None);
        assert_eq!(TOLD.lock().unwrap().is_some(), told && counts);
        // Open for one that is not understood, that names nobody who is there, or that
        // does not count. And the word is used up.
        let shut = std::env::var_os(SHUT).is_some_and(|shut| shut == "true");
        assert_eq!(!gate().is_open(), shut);
        assert_eq!(*TOLD.lock().unwrap(), None);
        return;
    }
    // This process: the ones below run while it is there.
    #[cfg(windows)]
    let there = {
        use std::os::windows::io::AsHandle;
        // SAFETY: the pseudo-handle of this process, which stands for as long as it runs.
        let own = unsafe {
            std::os::windows::io::BorrowedHandle::borrow_raw(
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
            )
        };
        word(&[Leaving {
            pid: std::process::id(),
            born: born(own.as_handle()).expect("a birth"),
        }])
    };
    #[cfg(not(windows))]
    let there: Option<String> = None;
    let words = [None, Some("nobody".into()), Some("4711:1".into()), there];
    for counts in [true, false] {
        for word in &words {
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            let shut = counts && cfg!(windows) && word == &words[3];
            again.args(["--exact", HERE, "--nocapture"]);
            again.env(COUNTS, counts.to_string());
            again.env(SHUT, shut.to_string());
            match word {
                Some(word) => again.env(name(), word),
                None => again.env_remove(name()),
            };
            let done = again.output().unwrap();
            let text = String::from_utf8_lossy(&done.stdout);
            assert!(done.status.success(), "{word:?}, {counts}: {text}");
            assert!(text.contains("1 passed"), "{word:?} ran nothing: {text}");
        }
    }
}

/// Real processes, in the place of a daemon that Windows has not finished ending.
#[cfg(windows)]
mod processes {
    use super::*;
    use std::os::windows::io::AsHandle;
    use std::process::{Child, Stdio};

    /// A program that ends by itself after `secs`.
    fn lives_for(secs: u32) -> Child {
        let mut ping = crate::start::system_command("ping");
        // One echo a second, the first at once.
        ping.args(["-n", &(secs + 1).to_string(), "127.0.0.1"]);
        let ping = ping.stdin(Stdio::null()).stdout(Stdio::null());
        ping.stderr(Stdio::null()).spawn().expect("ping starts")
    }

    fn end(child: &mut Child) {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    fn leaving(child: &Child) -> Leaving {
        Leaving {
            pid: child.id(),
            born: born(child.as_handle()).expect("a birth"),
        }
    }

    fn told(all: &[Leaving]) -> Gate {
        Gate::told(&word(all).expect("a word"))
    }

    /// The gate is shut for as long as the process is there, and opens with its end.
    async fn opens_after(secs: u32) {
        let began = Instant::now();
        let mut child = lives_for(secs);
        let gate = told(&[leaving(&child)]);
        assert_eq!(gate.waiting().map(|w| w.pids), Some(vec![child.id()]));
        gate.opened().await;
        let took = began.elapsed().as_secs() as u32;
        assert!(child.try_wait().unwrap().is_some(), "it still runs");
        assert!(gate.is_open());
        assert!((secs - 1..secs + 12).contains(&took), "{took} s for {secs}");
    }

    #[tokio::test]
    async fn the_gate_opens_when_the_process_has_left() {
        opens_after(3).await;
    }

    #[tokio::test]
    #[ignore = "takes half a minute"]
    async fn the_gate_opens_after_half_a_minute_too() {
        opens_after(30).await;
    }

    /// One that does not leave keeps it shut, and the state says for how long. Ended from
    /// outside after all, it opens.
    #[tokio::test]
    async fn a_process_that_never_leaves_keeps_the_gate_shut() {
        let mut child = lives_for(600);
        let gate = told(&[leaving(&child)]);
        let waits = tokio::time::timeout(Duration::from_secs(5), gate.opened());
        assert!(waits.await.is_err(), "open beside a process that is there");
        let waiting = gate.waiting().expect("it waits");
        assert_eq!(waiting.pids, [child.id()]);
        assert!(waiting.so_far >= Duration::from_secs(5));
        end(&mut child);
        let waits = tokio::time::timeout(Duration::from_secs(10), gate.opened());
        waits.await.expect("open once it is gone");
    }

    /// Nor is it waited for longer than the gate is shut at most. The state names it for as
    /// long as it is there.
    #[tokio::test(start_paused = true)]
    async fn a_process_that_never_leaves_does_not_keep_it_shut_for_ever() {
        let mut child = lives_for(600);
        let gate = told(&[leaving(&child)]);
        let began = Instant::now();
        let opens = tokio::time::timeout(2 * AT_MOST, gate.opened());
        opens.await.expect("still shut");
        assert!(began.elapsed() >= AT_MOST - Duration::from_secs(1));
        assert!(child.try_wait().unwrap().is_none(), "it has ended");
        assert_eq!(gate.waiting().map(|w| w.pids), Some(vec![child.id()]));
        end(&mut child);
        gate.gone().await;
        assert_eq!(gate.waiting(), None);
    }

    /// Two are leaving: shut until both are gone, and the state names the one that is not.
    #[tokio::test]
    async fn two_that_leave_are_both_waited_for() {
        let (mut first, mut second) = (lives_for(600), lives_for(600));
        let gate = told(&[leaving(&first), leaving(&second)]);
        end(&mut second);
        let named = async {
            while gate.waiting().map(|w| w.pids) != Some(vec![first.id()]) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let named = tokio::time::timeout(Duration::from_secs(10), named);
        named.await.expect("the first alone is named");
        end(&mut first);
        let waits = tokio::time::timeout(Duration::from_secs(10), gate.opened());
        waits.await.expect("open once both are gone");
    }

    /// The id is another program's now, or nobody's, or Windows' own, or its process has
    /// ended while somebody still holds a handle to it: there is nobody to wait for.
    #[test]
    fn a_process_that_is_not_the_one_is_not_waited_for() {
        let mut child = lives_for(600);
        let there = leaving(&child);
        let born_later = Leaving {
            born: there.born + 1,
            ..there
        };
        assert!(told(&[born_later]).is_open(), "another program's id");
        assert!(
            told(&[Leaving { pid: 0, born: 0 }]).is_open(),
            "the idle one"
        );
        assert!(told(&[Leaving { pid: 4, born: 0 }]).is_open(), "the kernel");
        assert!(!told(&[there]).is_open(), "the one itself");
        end(&mut child);
        assert!(told(&[there]).is_open(), "it has ended, and is held open");
        drop(child);
        assert!(told(&[there]).is_open(), "it is gone");
    }
}
