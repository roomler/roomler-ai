// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5554 — the cells of [`super`]: what a start makes of the note it finds, what a run
//! writes into its own, and what a disk that does not answer costs.

use super::*;
use std::sync::Mutex;
use std::time::Instant;

const ID: &str = "request-7";
const PID: u32 = 4711;
const START: u64 = 1_798_700_000;
/// The run's last note, an hour into it: the crash bookkeeping has long called it clean.
const ALIVE: u64 = START + 3_600;
const NOW: u64 = ALIVE + 130;

fn note() -> Note {
    Note {
        pid: PID,
        version: "0.4.277".into(),
        started_unix: START,
        boot: Some("boot-1".into()),
        alive_unix: ALIVE,
        exec: Some(LastExec {
            request_id: ID.into(),
            at_unix: ALIVE,
        }),
        ended_unix: None,
    }
}

fn seen() -> Seen {
    Seen {
        now_unix: NOW,
        boot: Some("boot-1".into()),
        host_saw_no_crash: false,
        log_written_unix: Some(ALIVE + 120),
    }
}

fn record(reason: CrashReason, pid: u32, at: u64) -> AgentCrashPayload {
    AgentCrashPayload {
        crashed_at_unix: at as i64,
        reason,
        summary: String::new(),
        log_tail: String::new(),
        agent_version: String::new(),
        os: String::new(),
        hostname: String::new(),
        pid,
        suppressed_since_last: 0,
    }
}

fn ended(note: &Note, seen: &Seen, records: Vec<AgentCrashPayload>) -> LastRunEnd {
    judge(Some(note), seen, || records)
}

/// The fault itself: an hour into a run the process is gone, and nothing says why. The
/// next start names the time between its last sign and now, and the command.
#[test]
fn a_run_ended_from_outside_is_said_with_its_last_command() {
    assert_eq!(
        ended(&note(), &seen(), vec![]),
        LastRunEnd {
            from_unix: Some(ALIVE + 120),
            to_unix: Some(NOW),
            exec: note().exec,
            ..LastRunEnd::of(LastRunEnd::NO_WORD)
        }
    );
    // With no command, and with a clock that was set back since.
    let quiet = Note {
        exec: None,
        ..note()
    };
    let back = Seen {
        now_unix: ALIVE,
        ..seen()
    };
    let end = ended(&quiet, &back, vec![]);
    assert_eq!((end.from_unix, end.to_unix), (Some(ALIVE), Some(ALIVE)));
    assert_eq!(end.exec, None);
}

#[test]
fn an_end_in_order_says_nothing() {
    let left = Note {
        ended_unix: Some(ALIVE),
        ..note()
    };
    let host = Seen {
        host_saw_no_crash: true,
        ..seen()
    };
    for end in [ended(&left, &seen(), vec![]), ended(&note(), &host, vec![])] {
        assert_eq!(end, LastRunEnd::of(LastRunEnd::IN_ORDER));
    }
}

#[test]
fn another_boot_is_the_computer_s_end_and_an_unknown_one_is_no_word_of_ours() {
    let of = |then: Option<&str>, now: Option<&str>| {
        let note = Note {
            boot: then.map(Into::into),
            ..note()
        };
        let seen = Seen {
            boot: now.map(Into::into),
            ..seen()
        };
        ended(&note, &seen, vec![]).how
    };
    assert_eq!(of(Some("boot-1"), Some("boot-2")), LastRunEnd::WITH_THE_OS);
    for (then, now) in [(None, Some("b")), (Some("b"), None), (None, None)] {
        assert_eq!(of(then, now), LastRunEnd::UNKNOWN);
    }
}

/// The device went back to a release from before the note and ran it for days, then
/// came here again: the note is still that of the run before those days.
#[test]
fn a_note_that_is_not_of_the_run_directly_before_says_nothing() {
    let days = Seen {
        now_unix: ALIVE + 3 * 86_400,
        log_written_unix: Some(ALIVE + 3 * 86_400 - 5),
        ..seen()
    };
    assert_eq!(
        ended(&note(), &days, vec![]),
        LastRunEnd::of(LastRunEnd::UNKNOWN)
    );
    // Nothing ran for those days: the run still is the one directly before.
    let off = Seen {
        log_written_unix: Some(ALIVE + 120),
        ..days.clone()
    };
    assert_eq!(ended(&note(), &off, vec![]).how, LastRunEnd::NO_WORD);
    // And with no log there is nothing to tell the two apart by.
    let no_log = Seen {
        log_written_unix: None,
        ..off
    };
    assert_eq!(ended(&note(), &no_log, vec![]).how, LastRunEnd::UNKNOWN);
}

#[test]
fn a_crash_record_of_that_run_is_named() {
    use CrashReason::{Panic, SupervisorDetected, WatchdogStall};
    let gone = ALIVE + 120;
    let of = |records: Vec<AgentCrashPayload>| {
        let end = ended(&note(), &seen(), records);
        assert_eq!(end.exec, note().exec, "the command comes with both words");
        (end.how, end.record)
    };
    let crash = |who: &str| (LastRunEnd::CRASH_RECORD.to_string(), Some(who.to_string()));
    let no_word = (LastRunEnd::NO_WORD.to_string(), None);
    assert_eq!(
        of(vec![record(WatchdogStall, PID, gone)]),
        crash(LastRunEnd::STALL)
    );
    assert_eq!(of(vec![record(Panic, PID, gone)]), crash(LastRunEnd::PANIC));
    // The service writes its own pid.
    assert_eq!(
        of(vec![record(SupervisorDetected, 12, gone + 1)]),
        crash(LastRunEnd::SERVICE)
    );
    // A panic that ended a task, and the daemon ran on for an hour.
    assert_eq!(of(vec![record(Panic, PID, START + 60)]), no_word);
    // Another process's, and one of a run before.
    assert_eq!(of(vec![record(Panic, 12, gone)]), no_word);
    assert_eq!(of(vec![record(SupervisorDetected, 12, START - 5)]), no_word);
}

/// A person may write the note of their own install. What is no note, or no id, is not
/// shown, and a wrong note changes this word alone.
#[test]
fn a_damaged_or_foreign_note_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(NOTE_FILE);
    assert_eq!(read(&path), None, "not there");
    let whole = serde_json::to_vec(&note()).unwrap();
    std::fs::write(&path, &whole).unwrap();
    assert_eq!(read(&path), Some(note()));
    let mut long = whole.clone();
    long.resize(NOTE_MAX as usize + 1, b' ');
    for wrong in [
        &b""[..],
        b"{",
        b"[]",
        &[0; 64],
        &whole[..whole.len() - 1],
        &long,
    ] {
        std::fs::write(&path, wrong).unwrap();
        assert_eq!(read(&path), None, "{} bytes", wrong.len());
        assert_eq!(
            judge(read(&path).as_ref(), &seen(), Vec::new),
            LastRunEnd::of(LastRunEnd::UNKNOWN)
        );
    }
    for id in ["", "two words", "\u{1b}[31mred", "a\nline", &"a".repeat(65)] {
        let odd = Note {
            exec: Some(LastExec {
                request_id: id.into(),
                at_unix: ALIVE,
            }),
            ..note()
        };
        let end = ended(&odd, &seen(), vec![]);
        assert_eq!((end.how.as_str(), end.exec), (LastRunEnd::NO_WORD, None));
    }
}

/// A run over a real file, as `open` runs one: what the next start reads of it.
struct Run {
    run: LastRun,
    judged: LastRunEnd,
}

fn run_on(path: &Path, beat: Duration) -> Run {
    let (from, to) = (path.to_path_buf(), path.to_path_buf());
    let seen = Seen {
        now_unix: unix_now(),
        log_written_unix: Some(unix_now()),
        ..seen()
    };
    let (run, judged) = LastRun::start(
        seen,
        With {
            read: Box::new(move || read(&from)),
            records: Box::new(Vec::new),
            write: Box::new(move |body| {
                crate::supervision::write_whole_in(
                    None,
                    &to,
                    body,
                    "test",
                    crate::supervision::Durable::Bytes,
                )
            }),
            beat,
        },
    )
    .unwrap();
    judged.blocking_recv().unwrap();
    let judged = run.before.get().cloned().unwrap();
    Run { run, judged }
}

#[test]
fn what_a_run_notes_is_what_the_next_start_says() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(NOTE_FILE);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let first = run_on(&path, BEAT);
    assert_eq!(first.judged.how, LastRunEnd::UNKNOWN, "no run before it");
    rt.block_on(first.run.exec_given("an earlier one", EXEC_WAIT));
    rt.block_on(first.run.exec_given(ID, EXEC_WAIT));
    // On the disk before the command starts: the daemon may not live through it.
    let on_disk = read(&path).unwrap();
    assert_eq!(on_disk.exec.unwrap().request_id, ID);
    assert_eq!(on_disk.ended_unix, None);
    // Gone, with no word.
    drop(first);

    let second = run_on(&path, BEAT);
    assert_eq!(second.judged.how, LastRunEnd::NO_WORD);
    assert_eq!(second.judged.exec.as_ref().unwrap().request_id, ID);
    // Its own note knows no command yet, and it leaves in order.
    second.run.ended().recv().unwrap();
    assert_eq!(read(&path).unwrap().exec, None);

    let third = run_on(&path, BEAT);
    assert_eq!(third.judged, LastRunEnd::of(LastRunEnd::IN_ORDER));
}

/// What [`a_note_that_is_not_of_the_run_directly_before_says_nothing`] stands on: a run
/// that does nothing says all the same that it is there.
#[test]
fn a_quiet_run_says_that_it_is_there() {
    let (wrote, writes) = mpsc::channel();
    let (run, _) = LastRun::start(
        seen(),
        With {
            read: Box::new(|| None),
            records: Box::new(Vec::new),
            write: Box::new(move |body| {
                let _ = wrote.send(serde_json::from_slice::<Note>(body).unwrap());
                Ok(())
            }),
            beat: Duration::from_millis(20),
        },
    )
    .unwrap();
    for _ in 0..3 {
        let note = writes.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(note.alive_unix > NOW, "the clock's time, not the start's");
    }
    drop(run);
}

/// A disk that does not answer. Each command waits its [`EXEC_WAIT`] and goes on, an end
/// its [`END_WAIT`], and the one thread of the runtime serves everything else meanwhile.
#[test]
fn a_write_that_hangs_holds_back_no_command_and_no_runtime() {
    let (let_go, held) = mpsc::channel::<()>();
    let calls = Arc::new(Mutex::new(0u32));
    let counted = calls.clone();
    let (run, judged) = LastRun::start(
        seen(),
        With {
            read: Box::new(|| Some(note())),
            records: Box::new(Vec::new),
            write: Box::new(move |_| {
                *counted.lock().unwrap() += 1;
                let _ = held.recv();
                Ok(())
            }),
            beat: BEAT,
        },
    )
    .unwrap();
    judged.blocking_recv().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ticks = Arc::new(Mutex::new(0u32));
        let count = ticks.clone();
        let other = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                *count.lock().unwrap() += 1;
            }
        });
        for _ in 0..2 {
            let began = Instant::now();
            run.exec_given(ID, EXEC_WAIT).await;
            let took = began.elapsed();
            assert!(took >= EXEC_WAIT, "it waited for its note: {took:?}");
            assert!(took < EXEC_WAIT * 6, "the command goes on: {took:?}");
        }
        other.abort();
        let ticks = *ticks.lock().unwrap();
        assert!(ticks >= 10, "the runtime's thread was held: {ticks} ticks");
    });
    assert_eq!(*calls.lock().unwrap(), 1, "the write that hangs is the one");
    let began = Instant::now();
    assert!(run.ended().recv_timeout(END_WAIT).is_err());
    assert!(began.elapsed() < END_WAIT * 6);
    drop(let_go);
}

/// A note that cannot be written costs a command nothing, and an end asks again: on
/// Windows another program can have the file open for a moment.
#[test]
fn a_write_that_fails_is_no_wait_and_the_end_asks_again() {
    let (wrote, writes) = mpsc::channel();
    let mut fails = 4;
    let (run, _) = LastRun::start(
        seen(),
        With {
            read: Box::new(|| None),
            records: Box::new(Vec::new),
            write: Box::new(move |body| {
                if fails > 0 {
                    fails -= 1;
                    return Err("in use".into());
                }
                let _ = wrote.send(serde_json::from_slice::<Note>(body).unwrap());
                Ok(())
            }),
            beat: BEAT,
        },
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let began = Instant::now();
    rt.block_on(run.exec_given(ID, Duration::from_secs(60)));
    assert!(began.elapsed() < Duration::from_secs(30));
    run.ended().recv().unwrap();
    let kept = writes.try_recv().expect("the end's word is on the disk");
    assert!(kept.ended_unix.is_some());
    assert_eq!(kept.exec.unwrap().request_id, ID);
}

/// The note comes before the command on both of its roads, and every end of the run
/// passes [`leaving`] or [`left`]: the run loop's arms through `note_stopping`, both
/// `main`s through `shut_down_runtime`, and the ends with no stop through `run_end`.
#[test]
fn the_note_stands_before_each_command_and_behind_each_end() {
    let squeezed = |src: &str| src.split_whitespace().collect::<String>();
    let signaling = squeezed(include_str!("signaling.rs"));
    let given = "crate::last_run::exec_given(&request_id).await;//#5554";
    for run in [
        "matchcrate::exec_service::ring(&request_id).await{",
        "crate::exec::shared().run(req,&crate::exec::redactor())",
    ] {
        assert_eq!(signaling.matches(run).count(), 1, "{run}");
        assert!(signaling.contains(&format!("{given}{run}")), "{run}");
    }
    let once = |src: &str, needle: &str| assert_eq!(squeezed(src).matches(needle).count(), 1);
    once(include_str!("lib.rs"), "last_run::leaving();");
    once(include_str!("app.rs"), "roomlerd::last_run::left();");
    once(include_str!("run_end.rs"), "crate::last_run::left();");
}
