// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the look's rules on a clock that stands still, the one question over
//! a stream in memory, and on Windows the pipes themselves, under names of the
//! tests' own.

use std::cell::Cell;
use std::io::{Error, ErrorKind};
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::Instant;

use super::*;
use crate::{Client, FlowInfo, PeerInfo, RestartStep, restart_step, wait_with};

const MS: Duration = Duration::from_millis(1);
const SEC: Duration = Duration::from_secs(1);

fn status_of(name: &str) -> NodeStatus {
    serde_json::from_str(&format!(
        r#"{{"node_id":"n","name":"{name}","version":"v","mode":"service","connected":true,
            "pid":7,"started_at_ms":1000}}"#
    ))
    .unwrap()
}

// ---- The look ---------------------------------------------------------------

/// What a made-up pipe does with one question.
#[derive(Clone, Copy, Debug)]
enum Does {
    Answers(Duration),
    /// It takes the question and is gone this long after.
    EndsAfter(Duration),
    Silent,
    /// It is there, with all its ends taken.
    Busy,
    Refuses(ErrorKind),
}

impl Does {
    async fn with(self, name: &str) -> std::io::Result<NodeStatus> {
        match self {
            Does::Answers(after) => {
                tokio::time::sleep(after).await;
                Ok(status_of(name))
            }
            Does::EndsAfter(after) => {
                tokio::time::sleep(after).await;
                Err(Error::new(ErrorKind::BrokenPipe, "gone"))
            }
            Does::Silent => std::future::pending().await,
            Does::Busy => Err(Error::from_raw_os_error(231)),
            Does::Refuses(kind) => Err(Error::new(kind, "the local pipe's own refusal")),
        }
    }
}

/// How a look went.
struct Went {
    found: std::io::Result<StatusFound>,
    after: Duration,
    /// Questions to the local pipe, and to the second pipe's names.
    local: usize,
    second: [usize; 2],
    /// When the person was told that it waits.
    said: Option<Duration>,
}

impl Went {
    /// Who answered, and whether it was the second pipe.
    fn who(&self) -> (&str, bool) {
        let f = self.found.as_ref().expect("an answer");
        (&f.status.name, f.beside)
    }
}

/// A look where the local pipe does `local(n)` with its `n`-th question, and the
/// second pipe's name `i` does `second(i, t)` at the time `t`.
async fn look_at(
    local: impl Fn(usize) -> Does,
    second: impl Fn(usize, Duration) -> Does,
    bounds: &Bounds,
) -> Went {
    let begun = Instant::now();
    let (asked, asked_second) = (Cell::new(0), [Cell::new(0), Cell::new(0)]);
    let said = Cell::new(None);
    let found = look(
        || {
            asked.set(asked.get() + 1);
            local(asked.get()).with("local")
        },
        |i| {
            asked_second[i].set(asked_second[i].get() + 1);
            second(i, begun.elapsed()).with(["one", "two"][i])
        },
        bounds,
        || assert!(said.replace(Some(begun.elapsed())).is_none(), "said once"),
    )
    .await;
    Went {
        found,
        after: begun.elapsed(),
        local: asked.get(),
        second: asked_second.map(Cell::into_inner),
        said: said.get(),
    }
}

const NOBODY: Does = Does::Refuses(ErrorKind::NotFound);
const NOT_TRUSTED: Does = Does::Refuses(ErrorKind::PermissionDenied);

/// A new daemon on a very busy computer: it has the second pipe's first name and
/// needs 8 s for each answer.
fn needs_8_s(name: usize, _at: Duration) -> Does {
    match name {
        0 => Does::Answers(8 * SEC),
        _ => NOBODY,
    }
}

#[tokio::test(start_paused = true)]
async fn a_local_pipe_that_answers_is_the_only_one_asked() {
    let went = look_at(
        |_| Does::Answers(900 * MS),
        |_, _| Does::Answers(Duration::ZERO),
        &Bounds::FOR_A_PERSON,
    )
    .await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!((went.local, went.second), (1, [0, 0]));
    assert_eq!((went.after, went.said), (900 * MS, None));
}

#[tokio::test(start_paused = true)]
async fn beside_a_silent_local_pipe_the_second_is_asked_every_second() {
    let opens_at_3_s = |i, t| match i {
        0 if t >= 3 * SEC => Does::Answers(Duration::ZERO),
        _ => NOBODY,
    };
    let went = look_at(|_| Does::Silent, opens_at_3_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("one", true));
    assert_eq!((went.after, went.local), (3 * SEC, 1));
    // Both names at 1, 2 and 3 s.
    assert!(matches!(went.second, [3, 2..=3]), "{:?}", went.second);
}

#[tokio::test(start_paused = true)]
async fn the_local_pipes_answer_wins_where_both_are_there() {
    let went = look_at(
        |_| Does::Answers(1500 * MS),
        |_, _| Does::Answers(500 * MS),
        &Bounds::FOR_A_PERSON,
    )
    .await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!(went.after, 1500 * MS);
}

#[tokio::test(start_paused = true)]
async fn a_busy_daemon_s_late_answer_is_no_error_and_the_person_is_told_once() {
    let went = look_at(
        |_| Does::Answers(45 * SEC),
        |_, _| NOBODY,
        &Bounds::FOR_A_PERSON,
    )
    .await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!((went.after, went.said), (45 * SEC, Some(5 * SEC)));
}

/// Neither a daemon nor a pipe: the refusal is there at once, after 0 s. A second
/// pipe of an owner that is not believed is none.
#[tokio::test(start_paused = true)]
async fn a_refusal_stands_at_once_where_there_is_no_second_pipe() {
    for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
        for second in [NOBODY, NOT_TRUSTED] {
            let went = look_at(
                |_| Does::Refuses(kind),
                |_, _| second,
                &Bounds::FOR_A_PERSON,
            )
            .await;
            let e = went.found.as_ref().unwrap_err();
            assert_eq!(
                (e.kind(), e.to_string()),
                (kind, "the local pipe's own refusal".into())
            );
            assert_eq!((went.after, went.said), (Duration::ZERO, None), "{kind}");
            assert_eq!((went.local, went.second), (2, [1, 1]), "{kind}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_local_pipe_that_refuses_has_the_second_asked_at_once() {
    for local in [NOBODY, NOT_TRUSTED, Does::Busy] {
        let only_two = |i, _| match i {
            1 => Does::Answers(10 * MS),
            _ => NOBODY,
        };
        let went = look_at(|_| local, only_two, &Bounds::FOR_A_PERSON).await;
        assert_eq!(went.who(), ("two", true), "{local:?}");
        assert_eq!((went.after, went.local), (10 * MS, 1), "{local:?}");
    }
}

/// A look where the local pipe is `local` all the time and the new daemon needs
/// 8 s: it is found, and it was asked once.
async fn finds_the_one_that_needs_8_s(local: Does) {
    let went = look_at(|_| local, needs_8_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("one", true), "{local:?}");
    assert_eq!((went.after, went.second[0]), (8 * SEC, 1), "{local:?}");
    assert_eq!(went.said, Some(5 * SEC), "{local:?}");
}

#[tokio::test(start_paused = true)]
async fn beside_a_busy_local_pipe_a_daemon_that_needs_8_s_is_found() {
    finds_the_one_that_needs_8_s(Does::Busy).await;
}

#[tokio::test(start_paused = true)]
async fn beside_a_local_pipe_that_is_not_trusted_a_daemon_that_needs_8_s_is_found() {
    finds_the_one_that_needs_8_s(NOT_TRUSTED).await;
}

#[tokio::test(start_paused = true)]
async fn without_a_local_pipe_a_daemon_that_needs_8_s_is_found() {
    finds_the_one_that_needs_8_s(NOBODY).await;
}

/// The local pipe is silent, then there is none, then there is a silent one again.
/// The question to the second pipe is open from the first second on, all the time.
#[tokio::test(start_paused = true)]
async fn what_the_local_pipe_does_never_ends_the_second_ones_open_question() {
    let silent_gone_silent = |n| match n {
        1 => Does::EndsAfter(3 * SEC),
        2 => NOBODY,
        _ => Does::Silent,
    };
    let went = look_at(silent_gone_silent, needs_8_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("one", true));
    assert_eq!(went.second[0], 1, "asked once");
    assert_eq!((went.after, went.local), (9 * SEC, 3));
}

#[tokio::test(start_paused = true)]
async fn a_busy_local_pipe_is_asked_again_each_second() {
    let taken_for_5_s = |n| match n {
        1..=5 => Does::Busy,
        _ => Does::Answers(Duration::ZERO),
    };
    let went = look_at(taken_for_5_s, |_, _| NOBODY, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!((went.after, went.local), (5 * SEC, 6));
}

/// The daemon takes the local pipe and closes the second between the look's two
/// questions.
#[tokio::test(start_paused = true)]
async fn a_second_pipe_that_has_just_closed_sends_the_look_back_to_the_local_one() {
    let taken_since = |n| match n {
        1 => NOBODY,
        _ => Does::Answers(Duration::ZERO),
    };
    let went = look_at(taken_since, |_, _| NOBODY, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!((went.local, went.after), (2, Duration::ZERO));
}

#[tokio::test(start_paused = true)]
async fn whoever_held_the_local_pipe_goes_while_the_question_is_open() {
    let new_daemon_since = |n| match n {
        1 => Does::EndsAfter(3 * SEC),
        _ => Does::Answers(Duration::ZERO),
    };
    let went = look_at(new_daemon_since, |_, _| NOBODY, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("local", false));
    assert_eq!((went.local, went.after), (2, 3 * SEC));
}

#[tokio::test(start_paused = true)]
async fn a_silent_or_busy_local_pipe_and_no_second_one_end_after_60_s() {
    for local in [Does::Silent, Does::Busy] {
        let went = look_at(|_| local, |_, _| NOBODY, &Bounds::FOR_A_PERSON).await;
        let e = went.found.as_ref().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut, "{local:?}");
        assert!(e.to_string().starts_with("no answer within 60 s."), "{e}");
        assert_eq!((went.after, went.said), (60 * SEC, Some(5 * SEC)));
    }
}

/// The name `status-1` may be one that an old daemon has left: it takes the
/// question and says nothing.
#[tokio::test(start_paused = true)]
async fn a_silent_first_name_does_not_hide_the_other_one() {
    let other_at_3_s = |i, t| match i {
        1 if t >= 3 * SEC => Does::Answers(Duration::ZERO),
        1 => NOBODY,
        _ => Does::Silent,
    };
    let went = look_at(|_| Does::Silent, other_at_3_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.who(), ("two", true));
    assert_eq!(went.after, 3 * SEC);

    // And beside a local pipe that refuses, to the look's end.
    let went = look_at(|_| NOT_TRUSTED, other_at_3_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!((went.who(), went.after), (("two", true), 3 * SEC));
    let silent_one = |i, _| match i {
        0 => Does::Silent,
        _ => NOBODY,
    };
    let went = look_at(|_| NOBODY, silent_one, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.found.unwrap_err().kind(), ErrorKind::TimedOut);
    assert_eq!((went.after, went.said), (60 * SEC, Some(5 * SEC)));
}

/// A second pipe that is there may still answer. Once it has gone the local
/// pipe's refusal stands.
#[tokio::test(start_paused = true)]
async fn a_second_pipe_that_goes_ends_the_look_with_the_refusal() {
    let goes_at_20_s = |i, t: Duration| match i {
        0 if t < 20 * SEC => Does::EndsAfter((20 * SEC).saturating_sub(t)),
        _ => NOBODY,
    };
    let went = look_at(|_| NOBODY, goes_at_20_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!(went.found.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(went.after, 20 * SEC);
}

#[tokio::test(start_paused = true)]
async fn a_second_pipe_with_all_its_places_taken_is_there() {
    let taken_for_10_s = |i, t| match i {
        0 if t < 10 * SEC => Does::Busy,
        0 => Does::Answers(Duration::ZERO),
        _ => NOBODY,
    };
    let went = look_at(|_| NOBODY, taken_for_10_s, &Bounds::FOR_A_PERSON).await;
    assert_eq!((went.who(), went.after), (("one", true), 10 * SEC));
}

/// The new daemon takes the first name after 5 s, and whoever had the other one
/// goes a second later.
#[tokio::test(start_paused = true)]
async fn one_name_that_goes_does_not_end_the_question_to_the_other() {
    let names = |i, t: Duration| match i {
        0 if t >= 5 * SEC => Does::Answers(8 * SEC),
        1 if t < 6 * SEC => Does::EndsAfter((6 * SEC).saturating_sub(t)),
        _ => NOBODY,
    };
    let went = look_at(|_| NOT_TRUSTED, names, &Bounds::FOR_A_PERSON).await;
    assert_eq!((went.who(), went.after), (("one", true), 13 * SEC));
}

// ---- The wait after a restart -----------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_probe_of_a_silent_or_busy_local_pipe_ends_with_the_callers_wait() {
    for rest in [Duration::ZERO, 2 * SEC, 5 * SEC, 42 * SEC] {
        for local in [Does::Silent, Does::Busy] {
            let bounds = Bounds::for_a_probe(rest);
            let went = look_at(|_| local, |_, _| NOBODY, &bounds).await;
            assert_eq!(went.after, rest, "{local:?}");
            assert_eq!(probed(went.found), RestartProbe::Busy);
        }
    }
}

/// The service has to be started then, so the caller hears it at once.
#[tokio::test(start_paused = true)]
async fn a_probe_says_at_once_that_there_is_no_pipe_at_all() {
    for rest in [SEC, 42 * SEC] {
        let went = look_at(|_| NOBODY, |_, _| NOBODY, &Bounds::for_a_probe(rest)).await;
        assert_eq!(went.after, Duration::ZERO);
        assert_eq!(probed(went.found), RestartProbe::Gone);
    }
}

/// How a wait of 60 s went.
struct Waited {
    got: Result<crate::Restarted, String>,
    after: Duration,
    /// When the service was started.
    starts: Vec<Duration>,
}

/// A wait where the local pipe does `local(n, t)` with a question at the time `t`,
/// after `n` starts of the service, and the second pipe's name `i` `second(i, t)`.
async fn wait_over(
    local: impl Fn(usize, Duration) -> Does,
    second: impl Fn(usize, Duration) -> Does,
    caller_starts: bool,
    beside_will_do: bool,
) -> Waited {
    let begun = Instant::now();
    let starts = std::cell::RefCell::new(Vec::new());
    let ask = || {
        let n = starts.borrow().len();
        local(n, begun.elapsed()).with("new")
    };
    let ask_second = |i| second(i, begun.elapsed()).with("new");
    let probe = |rest| {
        let (ask, ask_second) = (&ask, &ask_second);
        async move {
            let bounds = Bounds::for_a_probe(rest);
            probed(look(ask, ask_second, &bounds, || {}).await)
        }
    };
    let start = || {
        starts.borrow_mut().push(begun.elapsed());
        async { Ok(()) }
    };
    let old = DaemonInstance::leaving(7, 1);
    let got = wait_with(probe, old, caller_starts, start, 60 * SEC, beside_will_do).await;
    let after = begun.elapsed();
    let starts = starts.take();
    Waited { got, after, starts }
}

/// On a very busy computer the daemon has its local pipe and needs 8 s for each
/// answer. Nobody drops the question before that.
#[tokio::test(start_paused = true)]
async fn a_daemon_that_needs_8_s_for_each_answer_is_back_in_both_waits() {
    for beside_will_do in [true, false] {
        let slow = |_, _| Does::Answers(8 * SEC);
        let went = wait_over(slow, |_, _| NOBODY, true, beside_will_do).await;
        let back = crate::Restarted {
            pid: Some(7),
            beside: false,
        };
        assert_eq!((went.got, went.after), (Ok(back), 8 * SEC));
        assert!(went.starts.is_empty());
    }
}

/// The same daemon beside a local pipe that is busy: `roomler restart` is done, and
/// whoever needs the local pipe hears at the end that the new daemon runs. Nobody
/// starts the service.
#[tokio::test(start_paused = true)]
async fn beside_a_busy_local_pipe_a_daemon_that_needs_8_s_is_seen_by_both_waits() {
    let went = wait_over(|_, _| Does::Busy, needs_8_s, true, true).await;
    let back = crate::Restarted {
        pid: Some(7),
        beside: true,
    };
    assert_eq!((went.got, went.after), (Ok(back), 8 * SEC));
    assert!(went.starts.is_empty());

    let went = wait_over(|_, _| Does::Busy, needs_8_s, true, false).await;
    let words = went.got.unwrap_err();
    assert!(words.starts_with("the new daemon runs (pid 7)"), "{words}");
    assert_eq!(went.after, 60 * SEC);
    assert!(went.starts.is_empty());
}

/// Also where the pipe falls silent shortly before that, or refuses to the end.
#[tokio::test(start_paused = true)]
async fn a_silent_local_pipe_and_no_second_one_end_with_the_callers_wait() {
    for silent_from in [Duration::ZERO, 57 * SEC, 9999 * SEC] {
        let local = |_, t: Duration| match t {
            t if t >= silent_from => Does::Silent,
            // The looks after it come at 0.3 s, 0.8 s and so on: the last whole
            // pause would end at 60.3 s.
            t if t.is_zero() => Does::EndsAfter(300 * MS),
            _ => NOT_TRUSTED,
        };
        for beside_will_do in [true, false] {
            let went = wait_over(local, |_, _| NOBODY, true, beside_will_do).await;
            assert_eq!(
                (went.got, went.after),
                (Err("no new daemon answered within 60 s".into()), 60 * SEC),
                "silent from {silent_from:?}"
            );
            assert!(went.starts.is_empty());
        }
    }
}

/// The first start came to nothing, because the old daemon was still there. Its
/// pipe goes while a question to it is open, or while all its ends are taken, and
/// the service is started then.
#[tokio::test(start_paused = true)]
async fn a_pipe_that_goes_in_the_middle_of_a_look_has_the_service_started() {
    let goes_at = 20 * SEC;
    for busy in [false, true] {
        let local = |starts, t| match starts {
            0 => NOBODY,
            1 if t < goes_at && busy => Does::Busy,
            1 if t < goes_at => Does::EndsAfter(goes_at.saturating_sub(t)),
            1 => NOBODY,
            _ => Does::Answers(Duration::ZERO),
        };
        let went = wait_over(local, |_, _| NOBODY, true, false).await;
        // A busy pipe is asked each second, so it is seen within one.
        assert_eq!((went.starts.len(), went.starts[0]), (2, Duration::ZERO));
        let seen = went.starts[1];
        let within = if busy { SEC } else { Duration::ZERO };
        assert!(seen >= goes_at && seen <= goes_at + within, "{seen:?}");
        assert_eq!(went.got.unwrap().pid, Some(7));
        assert_eq!(went.after, seen + crate::RESTART_POLL);
    }
}

/// The app awaits its wait in a task that may move between threads.
#[test]
fn the_look_and_the_waits_may_move_between_threads() {
    fn may_move<T: Send>(_: T) {}
    let old = DaemonInstance::leaving(7, 1);
    let start = || async { Ok(()) };
    may_move(find_status(|| {}));
    may_move(crate::wait_for_restart(old, true, start, SEC));
    may_move(crate::wait_for_restart_or_beside(old, true, start, SEC));
}

#[test]
fn a_probe_tells_a_daemon_with_the_local_pipe_from_one_beside_it() {
    let new = DaemonInstance::leaving(7, 1000);
    let found = |beside| {
        Ok(StatusFound {
            status: status_of("h"),
            beside,
        })
    };
    let refused = |kind: ErrorKind| Err(Error::from(kind));
    assert_eq!(probed(found(false)), RestartProbe::Up(new));
    assert_eq!(probed(found(true)), RestartProbe::Beside(new));
    assert_eq!(probed(refused(ErrorKind::NotFound)), RestartProbe::Gone);
    assert_eq!(
        probed(refused(ErrorKind::ConnectionRefused)),
        RestartProbe::Gone
    );
    assert_eq!(probed(refused(ErrorKind::TimedOut)), RestartProbe::Busy);

    // It is no "back", nothing is started for it, and the one that leaves does
    // not count.
    let step = |probe, leaving| restart_step(probe, leaving, true, true);
    let old = DaemonInstance::leaving(7, 1);
    let beside = RestartProbe::Beside(new);
    assert_eq!(step(beside, old), RestartStep::Beside(Some(7)));
    assert_eq!(step(beside, new), RestartStep::Wait);
}

/// The wait on a clock that stands still: what `beside_will_do` gets, and when.
/// The local pipe is the new daemon's after `free_after`.
async fn wait_for(
    beside_will_do: bool,
    free_after: Duration,
) -> (Result<crate::Restarted, String>, Duration) {
    let begun = Instant::now();
    let probe = |_| async {
        let new = DaemonInstance::leaving(8, 2000);
        if begun.elapsed() >= free_after {
            RestartProbe::Up(new)
        } else {
            RestartProbe::Beside(new)
        }
    };
    let start = || async { panic!("nothing is started beside a daemon that runs") };
    let old = DaemonInstance::leaving(7, 1000);
    let got = wait_with(probe, old, true, start, 60 * SEC, beside_will_do).await;
    (got, begun.elapsed())
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_reads_the_status_is_back_beside_a_held_pipe_and_the_others_go_on() {
    let back = |beside| {
        Ok(crate::Restarted {
            pid: Some(8),
            beside,
        })
    };
    assert_eq!(wait_for(true, 20 * SEC).await, (back(true), Duration::ZERO));
    assert_eq!(wait_for(false, 20 * SEC).await, (back(false), 20 * SEC));
}

#[tokio::test(start_paused = true)]
async fn the_others_wait_has_an_end_with_its_words() {
    let (got, after) = wait_for(false, 9999 * SEC).await;
    let words = got.unwrap_err();
    assert_eq!(after, 60 * SEC);
    assert!(
        words.starts_with("the new daemon runs (pid 8), but after 60 s another process"),
        "{words}"
    );
}

#[test]
fn a_person_is_told_what_works_and_after_five_minutes_what_helps() {
    let found = |beside| StatusFound {
        status: status_of("h"),
        beside,
    };
    let started = 1000;
    assert_eq!(found(false).note(started + 3_600_000), None);
    let soon = found(true).note(started + 299_999).unwrap();
    assert!(
        soon.ends_with("Commands that change something work once that process is gone."),
        "{soon}"
    );
    let late = found(true).note(started + 420_000).unwrap();
    assert!(
        late.ends_with("It has been so for 7 minutes: restarting Windows ends it."),
        "{late}"
    );
}

// ---- The one question -------------------------------------------------------

/// A daemon that has nothing but its status: whatever else a request reaches
/// ends the test.
#[derive(Default)]
struct NothingElse {
    asked: AtomicUsize,
    /// How long it needs for its status.
    needs: Duration,
}

#[async_trait::async_trait]
impl LocalApiState for NothingElse {
    fn status(&self) -> NodeStatus {
        self.asked.fetch_add(1, Ordering::SeqCst);
        status_of("new")
    }
    async fn status_view(&self) -> NodeStatus {
        tokio::time::sleep(self.needs).await;
        self.status()
    }
    fn peers(&self) -> Vec<PeerInfo> {
        panic!("the peers were asked for")
    }
    fn flows(&self) -> Vec<FlowInfo> {
        panic!("the flows were asked for")
    }
    fn consent_pending(&self) -> Vec<crate::ConsentRequest> {
        panic!("the questions were asked for")
    }
    fn consent_decide(&self, _session_id: &str, _allow: bool) -> bool {
        panic!("a question was answered")
    }
    async fn config_set(&self, _key: &str, _value: Option<&str>) -> Response {
        panic!("a setting was changed")
    }
    async fn restart_daemon(&self, _reason: &str) -> Response {
        panic!("a restart was asked for")
    }
    async fn exec_remote(
        &self,
        _node: &str,
        _shell: &str,
        _command: &str,
        _timeout_ms: u64,
    ) -> Response {
        panic!("a command was run")
    }
}

/// One connection with the daemon's own limits, and it has an end.
async fn served(stream: DuplexStream, state: &NothingElse) -> std::io::Result<()> {
    let connection = answer_one(stream, state, CLIENT_WITHIN);
    let ends = tokio::time::timeout(600 * SEC, connection).await;
    ends.expect("the connection ends")
}

/// What `answer_one` sends back for `sent`.
async fn answered(state: &NothingElse, sent: &[u8]) -> String {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    client.write_all(sent).await.unwrap();
    client.shutdown().await.unwrap();
    served(server, state).await.unwrap();
    let mut got = String::new();
    client.read_to_string(&mut got).await.unwrap();
    got
}

#[tokio::test]
async fn only_the_status_is_answered_and_no_other_request_reaches_the_daemon() {
    let state = NothingElse::default();
    let got = answered(&state, b"{\"t\":\"status\"}\n").await;
    assert_eq!(
        serde_json::from_str::<Response>(&got).unwrap(),
        Response::Status(Box::new(status_of("new")))
    );
    assert_eq!(state.asked.load(Ordering::SeqCst), 1);

    for line in [
        r#"{"t":"peers"}"#,
        r#"{"t":"flows"}"#,
        r#"{"t":"consent_pending"}"#,
        r#"{"t":"consent_decide","d":{"session_id":"s","allow":true}}"#,
        r#"{"t":"config_get"}"#,
        r#"{"t":"config_set","d":{"key":"files_dir","value":"C:\\x"}}"#,
        r#"{"t":"restart_daemon","d":{"reason":"r"}}"#,
        r#"{"t":"exec_remote","d":{"node":"n","shell":"s","command":"c","timeout_ms":1}}"#,
        r#"{"t":"external_password_clear"}"#,
        r#"{"t":"tail_log","d":{"source":"daemon"}}"#,
        r#"{"t":"a_verb_of_a_later_release"}"#,
        r#"{"t":"status"}{"t":"restart_daemon","d":{"reason":"r"}}"#,
        "",
        "no json",
    ] {
        let got = answered(&state, format!("{line}\n").as_bytes()).await;
        match serde_json::from_str::<Response>(&got) {
            Ok(Response::Error { message }) => assert_eq!(message, ONLY_THE_STATUS, "{line}"),
            other => panic!("{line}: {other:?}"),
        }
    }
    assert_eq!(state.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn one_question_a_connection_and_none_over_4_kb() {
    let state = NothingElse::default();
    let twice = answered(&state, b"{\"t\":\"status\"}\n{\"t\":\"status\"}\n").await;
    assert_eq!(twice.lines().count(), 1, "{twice}");

    let padded = |n: usize| format!("{}{}\n", r#"{"t":"status"}"#, " ".repeat(n));
    let fits = padded(QUESTION_BYTES as usize - 15);
    assert_eq!(fits.len(), 4096);
    assert_eq!(answered(&state, fits.as_bytes()).await.lines().count(), 1);
    let one_more = padded(QUESTION_BYTES as usize - 14);
    assert_eq!(answered(&state, one_more.as_bytes()).await, "");
    // And an end without a question.
    assert_eq!(answered(&state, b"{\"t\":\"status\"}").await, "");
}

/// On a very busy computer the daemon needs 8 s for each answer, and that is no
/// fault of the client's.
#[tokio::test(start_paused = true)]
async fn a_status_that_takes_8_s_is_delivered() {
    let needs = 8 * SEC;
    let state = NothingElse {
        needs,
        ..Default::default()
    };
    let (client, server) = tokio::io::duplex(64 * 1024);
    let begun = Instant::now();
    let asks = async { Client::over(client).status().await };
    let (status, served) = tokio::join!(asks, served(server, &state));
    assert_eq!(status.expect("the status").name, "new");
    assert_eq!(begun.elapsed(), needs);
    served.unwrap();
}

/// The same with a limit: nobody waits longer than the longest look.
#[tokio::test(start_paused = true)]
async fn a_status_that_never_comes_is_given_up_after_60_s() {
    let state = NothingElse {
        needs: 3600 * SEC,
        ..Default::default()
    };
    let (client, server) = tokio::io::duplex(64 * 1024);
    let begun = Instant::now();
    let asks = async { Client::over(client).status().await };
    let (status, _) = tokio::join!(asks, served(server, &state));
    assert!(status.is_err());
    assert_eq!(begun.elapsed(), 60 * SEC);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_never_asks_is_ended_after_5_s() {
    for begins in [&b""[..], b"{\"t\":\"stat"] {
        let state = NothingElse::default();
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        client.write_all(begins).await.unwrap();
        let begun = Instant::now();
        assert!(served(server, &state).await.is_err());
        assert_eq!(begun.elapsed(), 5 * SEC);
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!((got.len(), state.asked.load(Ordering::SeqCst)), (0, 0));
    }
}

/// Where the answer does not fit, and where it does and the client never closes.
#[tokio::test(start_paused = true)]
async fn a_client_that_never_reads_is_ended_5_s_after_the_answer() {
    for room in [16, 64 * 1024] {
        for needs in [Duration::ZERO, 8 * SEC] {
            let state = NothingElse {
                needs,
                ..Default::default()
            };
            let (mut client, server) = tokio::io::duplex(room);
            client.write_all(b"{\"t\":\"status\"}\n").await.unwrap();
            let begun = Instant::now();
            assert!(served(server, &state).await.is_err());
            assert_eq!(begun.elapsed(), needs + 5 * SEC, "room for {room}");
        }
    }
}

// ---- The pipes --------------------------------------------------------------

#[cfg(windows)]
mod on_windows {
    use std::sync::Arc;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio::sync::watch;

    use super::*;
    use crate::{PipeSecurity, SYSTEM_SID, connect_windows_at, open_pipe_client};

    /// The look's bounds for pipes that are really there.
    const SHORT: Bounds = Bounds {
        alone: Duration::from_millis(300),
        again: Duration::from_millis(50),
        says: Duration::from_secs(2),
        end: Duration::from_secs(4),
    };
    const OPENED: &str = "the status can be read on a second pipe";
    const NONE: &str = "no second pipe for the status";

    fn me() -> String {
        crate::own_account_sid().expect("this process's own account")
    }

    /// A pipe name of this test's own.
    fn name(word: &str) -> String {
        format!(r"\\.\pipe\roomler-test-{word}-{}", std::process::id())
    }

    /// `name`, held by somebody who never answers on it.
    fn held(name: &str) -> NamedPipeServer {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)
            .expect("the name is free before the test takes it")
    }

    /// Is there a pipe of that name?
    async fn is_there(name: &str) -> bool {
        match open_pipe_client(name).await {
            Ok(_) => true,
            Err(e) => e.kind() != ErrorKind::NotFound,
        }
    }

    /// A new daemon on names of its own.
    struct Daemon {
        local: String,
        second: [String; 2],
        log: roomler_log_capture::Captured,
        _scope: roomler_log_capture::Scope,
        stop: watch::Sender<bool>,
        serves: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    /// What of its second pipe a test sets itself.
    struct Set {
        opens_after: Duration,
        client_within: Duration,
        /// How long it needs for its status.
        needs: Duration,
        owner: String,
        /// False for a daemon from before this change.
        has_one: bool,
    }

    impl Default for Set {
        fn default() -> Self {
            Self {
                opens_after: 100 * MS,
                client_within: 5 * SEC,
                needs: Duration::ZERO,
                owner: me(),
                has_one: true,
            }
        }
    }

    impl Daemon {
        fn start(word: &str, set: Set) -> Self {
            let local = name(word);
            let second = ["1", "2"].map(|n| name(&format!("{word}-second-{n}")));
            let pipe = set.has_one.then(|| SecondPipe {
                names: second.clone(),
                owner: set.owner,
                opens_after: set.opens_after,
                client_within: set.client_within,
            });
            let log = roomler_log_capture::Captured::default();
            let scope =
                roomler_log_capture::set_default(roomler_log_capture::fmt(log.clone()).finish());
            let (stop, stopped) = watch::channel(false);
            let at = local.clone();
            let serves = tokio::spawn(async move {
                let state: Arc<dyn LocalApiState> = Arc::new(NothingElse {
                    needs: set.needs,
                    ..Default::default()
                });
                crate::serve_windows_with(&at, state, stopped, 2, pipe).await
            });
            Self {
                local,
                second,
                log,
                _scope: scope,
                stop,
                serves,
            }
        }

        /// `roomler status` as it asks these names.
        async fn look(&self) -> std::io::Result<StatusFound> {
            self.look_within(&SHORT).await
        }

        async fn look_within(&self, bounds: &Bounds) -> std::io::Result<StatusFound> {
            let owner = me();
            look(
                || async { connect_windows_at(&self.local).await?.status().await },
                |n| ask_second(&self.second[n], &owner),
                bounds,
                || {},
            )
            .await
        }

        async fn said(&self, words: &str) {
            for _ in 0..200 {
                if self.log.text().contains(words) {
                    return;
                }
                tokio::time::sleep(20 * MS).await;
            }
            panic!("never said \"{words}\": {}", self.log.text());
        }

        fn times(&self, words: &str) -> usize {
            self.log.text().matches(words).count()
        }

        async fn end(self) {
            self.stop.send(true).unwrap();
            self.serves.await.unwrap().unwrap();
        }
    }

    /// The fault itself: a local pipe that takes the question and never answers,
    /// and then, its one end used up, one that is busy.
    #[tokio::test]
    async fn the_new_daemons_status_is_read_beside_a_held_pipe() {
        let _held = held(&name("held"));
        let daemon = Daemon::start("held", Set::default());
        for _ in 0..3 {
            let found = daemon.look().await.expect("the new daemon's status");
            assert_eq!((found.status.name.as_str(), found.beside), ("new", true));
        }
        daemon.end().await;
    }

    /// A daemon that needs more than three times as long for its status as a client
    /// may for its question.
    #[tokio::test]
    async fn a_daemon_that_needs_long_for_its_status_is_read_beside_a_held_pipe() {
        let _held = held(&name("slow"));
        let (client_within, needs) = (300 * MS, SEC);
        let daemon = Daemon::start(
            "slow",
            Set {
                client_within,
                needs,
                ..Set::default()
            },
        );
        let found = daemon.look().await.expect("the new daemon's status");
        assert_eq!((found.status.name.as_str(), found.beside), ("new", true));
        daemon.end().await;
    }

    /// The same against a daemon from before this change: an end, in words, beside a
    /// silent pipe and beside a busy one.
    #[tokio::test]
    async fn beside_an_older_daemon_the_look_has_an_end() {
        let _held = held(&name("older"));
        let has_one = false;
        let daemon = Daemon::start(
            "older",
            Set {
                has_one,
                ..Set::default()
            },
        );
        // A busy pipe is tried for 315 ms before it counts as busy, and the local
        // pipe has longer than that alone, as the product's.
        let bounds = Bounds {
            alone: 700 * MS,
            end: SEC,
            ..SHORT
        };
        let e = daemon.look_within(&bounds).await.expect_err("no answer");
        assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
        let busy = open_pipe_client(&daemon.local).await;
        assert!(is_busy(&busy.expect_err("its one end is used up")));
        let e = daemon.look_within(&bounds).await.expect_err("no answer");
        assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
        daemon.end().await;
    }

    /// An older command knows the local pipe alone. It is as it was: no answer
    /// while the pipe is held, and the status once it is free. The second pipe is
    /// closed then.
    #[tokio::test]
    async fn a_pipe_that_comes_free_closes_the_second_one() {
        let held = held(&name("free"));
        let daemon = Daemon::start("free", Set::default());
        daemon.said(OPENED).await;
        {
            let mut older = connect_windows_at(&daemon.local).await.expect("it opens");
            let silent = tokio::time::timeout(300 * MS, older.status()).await;
            assert!(silent.is_err(), "nobody is behind it");
        }
        drop(held);
        daemon.said("localapi: named-pipe listener up").await;
        for name in &daemon.second {
            for left in (0..50).rev() {
                if !is_there(name).await {
                    break;
                }
                assert!(left > 0, "{name} is still there");
                tokio::time::sleep(20 * MS).await;
            }
        }
        let found = daemon.look().await.unwrap();
        assert_eq!((found.status.name.as_str(), found.beside), ("new", false));
        let mut older = connect_windows_at(&daemon.local).await.unwrap();
        assert_eq!(older.status().await.unwrap().name, "new");
        daemon.end().await;
    }

    /// The product's own 2 s. An ordinary restart's pipe was free after 1.7 s at the
    /// latest.
    #[tokio::test(start_paused = true)]
    async fn a_start_with_a_free_pipe_or_a_short_hold_opens_no_second_one() {
        for (word, hold) in [("clean", None), ("short", Some(1900 * MS))] {
            let holder = hold.map(|_| held(&name(word)));
            let opens_after = OPENS_AFTER;
            let daemon = Daemon::start(
                word,
                Set {
                    opens_after,
                    ..Set::default()
                },
            );
            tokio::time::sleep(hold.unwrap_or(100 * MS)).await;
            drop(holder);
            tokio::time::sleep(5 * SEC).await;
            assert_eq!(daemon.times("localapi: named-pipe listener up"), 1);
            assert_eq!(daemon.times("second pipe"), 0, "{}", daemon.log.text());
            tokio::time::resume();
            assert!(!is_there(&daemon.second[0]).await, "{word}");
            assert!(!daemon.look().await.unwrap().beside, "{word}");
            daemon.end().await;
            tokio::time::pause();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pipe_that_is_held_for_two_seconds_has_the_second_one_at_once() {
        let _held = held(&name("two"));
        let opens_after = OPENS_AFTER;
        let daemon = Daemon::start(
            "two",
            Set {
                opens_after,
                ..Set::default()
            },
        );
        tokio::time::sleep(1900 * MS).await;
        assert_eq!(daemon.times(OPENED), 0, "{}", daemon.log.text());
        tokio::time::sleep(200 * MS).await;
        assert_eq!(daemon.times(OPENED), 1, "{}", daemon.log.text());
        daemon.end().await;
    }

    /// Hours on a clock that stands still, then a question on the real one.
    #[tokio::test(start_paused = true)]
    async fn a_pipe_that_is_held_for_hours_has_the_second_one_all_the_time() {
        let _held = held(&name("hours"));
        let daemon = Daemon::start("hours", Set::default());
        tokio::time::sleep(6 * 3600 * SEC).await;
        assert_eq!(daemon.times(OPENED), 1, "{}", daemon.log.text());
        tokio::time::resume();
        let found = daemon.look().await.unwrap();
        assert_eq!((found.status.name.as_str(), found.beside), ("new", true));
        daemon.end().await;
    }

    #[tokio::test]
    async fn a_first_name_that_is_taken_leaves_the_other_one() {
        let _held = held(&name("other"));
        let _first = held(&name("other-second-1"));
        let daemon = Daemon::start("other", Set::default());
        daemon.said(OPENED).await;
        // The log writes a backslash twice.
        let other = daemon.second[1].trim_start_matches(r"\\.\pipe\");
        assert!(daemon.log.text().contains(other), "{}", daemon.log.text());
        let found = daemon.look().await.unwrap();
        assert_eq!((found.status.name.as_str(), found.beside), ("new", true));
        daemon.end().await;
    }

    /// Where neither name can be had there is no second pipe, and everything is
    /// as it was: one line, however long it lasts.
    #[tokio::test(start_paused = true)]
    async fn where_no_name_can_be_had_there_is_one_line_and_no_second_pipe() {
        let _held = held(&name("none"));
        let _first = held(&name("none-second-1"));
        let second = held(&name("none-second-2"));
        let daemon = Daemon::start("none", Set::default());
        tokio::time::sleep(300 * SEC).await;
        assert_eq!((daemon.times(NONE), daemon.times(OPENED)), (1, 0));
        drop(second);
        tokio::time::sleep(31 * SEC).await;
        assert_eq!((daemon.times(NONE), daemon.times(OPENED)), (1, 1));
        daemon.end().await;
    }

    /// Only a daemon that runs as the pipe's owner has one, and says nothing of it
    /// otherwise.
    #[tokio::test(start_paused = true)]
    async fn a_daemon_of_another_account_has_no_second_pipe() {
        if me() == SYSTEM_SID {
            return;
        }
        let _held = held(&name("person"));
        let owner = SYSTEM_SID.to_string();
        let daemon = Daemon::start(
            "person",
            Set {
                owner,
                ..Set::default()
            },
        );
        tokio::time::sleep(300 * SEC).await;
        assert_eq!(daemon.times("second pipe"), 0, "{}", daemon.log.text());
        daemon.end().await;
    }

    /// The second pipe of any owner but the one that is asked for is refused
    /// before a byte is sent.
    #[tokio::test]
    async fn a_second_pipe_of_another_owner_is_not_asked() {
        const ADMINISTRATORS: &str = "S-1-5-32-544";
        let elevated = crate::process_token(std::process::id()).and_then(|t| t.elevated);
        let mut owners = vec![me()];
        if elevated == Some(true) {
            owners.push(ADMINISTRATORS.into());
        }
        owners.retain(|o| o != SYSTEM_SID);
        for (n, owner) in owners.into_iter().enumerate() {
            // A name for each: Windows can still have the pipe of the turn before.
            let pipe = name(&format!("owner-{n}"));
            let mut security = PipeSecurity::new(&second_pipe_sddl(&owner)).unwrap();
            // SAFETY: `security` outlives the call.
            let mut server = unsafe {
                ServerOptions::new()
                    .first_pipe_instance(true)
                    .create_with_security_attributes_raw(&pipe, security.as_ptr())
            }
            .unwrap_or_else(|e| panic!("no pipe that belongs to {owner}: {e}"));
            // Nobody answers on this one, so a question that is sent never ends.
            let asked = tokio::time::timeout(2 * SEC, ask_second(&pipe, SECOND_PIPE_OWNER));
            let answer = asked.await.unwrap_or_else(|_| panic!("{owner} was asked"));
            let e = answer.expect_err(&owner);
            assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{owner}: {e}");
            assert!(e.to_string().contains(&owner), "{owner}: {e}");
            let _ = server.connect().await;
            let mut got = Vec::new();
            let _ = server.read_to_end(&mut got).await;
            assert_eq!(got, b"", "nothing was sent to {owner}");
        }
    }

    /// Four silent clients: a fifth question waits for a place, and a silent one
    /// has its place for a set time only.
    #[tokio::test]
    async fn a_silent_client_keeps_its_place_for_a_set_time_only() {
        let _held = held(&name("four"));
        let client_within = 1500 * MS;
        let daemon = Daemon::start(
            "four",
            Set {
                client_within,
                ..Set::default()
            },
        );
        daemon.said(OPENED).await;
        let begun = Instant::now();
        let mut silent = Vec::new();
        for _ in 0..4 {
            silent.push(open_pipe_client(&daemon.second[0]).await.unwrap());
        }
        let owner = me();
        let fifth = tokio::time::timeout(5 * SEC, ask_second(&daemon.second[0], &owner));
        let status = fifth.await.expect("it has its turn in time").unwrap();
        assert_eq!(status.name, "new");
        let after = begun.elapsed();
        assert!(after >= 1400 * MS, "a fifth at once: {after:?}");
        // Their pipes are closed.
        let mut got = [0u8; 1];
        let read = tokio::time::timeout(SEC, silent[0].read(&mut got)).await;
        assert!(!matches!(read, Ok(Ok(n)) if n > 0) && read.is_ok());
        daemon.end().await;
    }

    /// Over the pipe itself: an order is refused, and the connection ends with its
    /// one answer.
    #[tokio::test]
    async fn an_order_over_the_second_pipe_is_refused() {
        let _held = held(&name("order"));
        let daemon = Daemon::start("order", Set::default());
        daemon.said(OPENED).await;
        let order = Request::RestartDaemon { reason: "r".into() };
        let mut client = Client::over(open_pipe_client(&daemon.second[0]).await.unwrap());
        match client.request(&order).await.unwrap() {
            Response::Error { message } => assert_eq!(message, ONLY_THE_STATUS),
            other => panic!("{other:?}"),
        }
        assert!(client.status().await.is_err(), "one question a connection");
        daemon.end().await;
    }

    /// The product's own: below the prefix, SYSTEM's, and for SYSTEM's alone.
    #[test]
    fn the_products_second_pipe_is_systems() {
        let product = SecondPipe::of_the_daemon();
        assert_eq!(product.owner, "S-1-5-18");
        assert_eq!(SECOND_PIPE_OWNER, "S-1-5-18");
        for name in &product.names {
            assert!(
                name.starts_with(r"\\.\pipe\ProtectedPrefix\Administrators\"),
                "{name}"
            );
        }
        assert_ne!(product.names[0], product.names[1]);
        assert_eq!(product.opens_after, 2 * SEC);
        assert_eq!(product.client_within, 5 * SEC);
        let mut security = PipeSecurity::new(&second_pipe_sddl(&product.owner)).unwrap();
        assert!(!security.as_ptr().is_null());
        assert_eq!(owner_of(&security), "S-1-5-18");
    }

    /// The owner that a descriptor names.
    fn owner_of(security: &PipeSecurity) -> String {
        use windows_sys::Win32::Security::{GetSecurityDescriptorOwner, PSID};
        let mut owner: PSID = std::ptr::null_mut();
        let mut defaulted = 0;
        // SAFETY: a live descriptor; `owner` points into it.
        let ok = unsafe { GetSecurityDescriptorOwner(security.psd, &mut owner, &mut defaulted) };
        assert_ne!(ok, 0);
        crate::sid_text(owner).expect("the descriptor has an owner")
    }

    /// What the two names rest on, and Microsoft does not document: without an
    /// administrator's rights no pipe can be made below the prefix. The same call
    /// with an ordinary name works, so this cell reads what it means to.
    #[test]
    fn a_program_without_an_administrators_rights_makes_no_pipe_below_the_prefix() {
        let test = format!("roomler-test-prefix-{}", std::process::id());
        let below = format!(r"\\.\pipe\ProtectedPrefix\Administrators\{test}\status-1");
        let control = format!(r"\\.\pipe\{test}-control");
        let (below, control) =
            without_an_administrators_rights(move || (raw_create(&below), raw_create(&control)));
        assert_eq!(below, Err(5), "access denied");
        assert_eq!(control, Ok(()));
    }

    /// Make the pipe and let it go again: the error's number, if there is one.
    fn raw_create(name: &str) -> Result<(), u32> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
        };
        use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated name and the default descriptor; the handle is
        // closed below, once.
        unsafe {
            let pipe = CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                512,
                512,
                0,
                std::ptr::null(),
            );
            if pipe == INVALID_HANDLE_VALUE {
                return Err(GetLastError());
            }
            CloseHandle(pipe);
        }
        Ok(())
    }

    /// `run` on a thread with this process's own rights less an administrator's,
    /// so it says the same in an elevated test run as in any other.
    fn without_an_administrators_rights<T: Send + 'static>(
        run: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::{
            CreateRestrictedToken, ImpersonateLoggedOnUser, LUA_TOKEN, TOKEN_ALL_ACCESS,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        std::thread::spawn(move || {
            let (mut own, mut less) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: this process's own token and a lesser copy of it, each closed
            // once. The thread ends with the copy still on it.
            unsafe {
                assert_ne!(
                    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own),
                    0
                );
                let made = CreateRestrictedToken(
                    own,
                    LUA_TOKEN,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut less,
                );
                assert_ne!(made, 0, "{}", Error::last_os_error());
                let taken = ImpersonateLoggedOnUser(less);
                assert_ne!(taken, 0, "{}", Error::last_os_error());
                CloseHandle(own);
                CloseHandle(less);
            }
            run()
        })
        .join()
        .unwrap()
    }
}
