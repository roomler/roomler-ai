// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the look's rules on a clock that stands still, the one question over
//! a stream in memory, and on Windows the pipes themselves, under names of the
//! tests' own.

use std::cell::Cell;
use std::io::{Error, ErrorKind};

use tokio::time::Instant;

use super::*;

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

// ---- The pipes --------------------------------------------------------------

#[cfg(windows)]
mod on_windows {
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;

    use super::*;
    use crate::{PipeSecurity, SYSTEM_SID};

    fn me() -> String {
        crate::own_account_sid().expect("this process's own account")
    }

    /// A pipe name of this test's own.
    fn name(word: &str) -> String {
        format!(r"\\.\pipe\roomler-test-{word}-{}", std::process::id())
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
            let mut security = PipeSecurity::new(&format!("O:{owner}D:(A;;GA;;;{owner})")).unwrap();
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

    /// The product's names and the owner it is asked for.
    #[test]
    fn the_products_second_pipe_is_systems() {
        assert_eq!(SECOND_PIPE_OWNER, "S-1-5-18");
        assert_ne!(SECOND_PIPE_NAMES[0], SECOND_PIPE_NAMES[1]);
        for name in SECOND_PIPE_NAMES {
            assert!(
                name.starts_with(r"\\.\pipe\ProtectedPrefix\Administrators\"),
                "{name}"
            );
        }
    }
}
