// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — the token of the person signed in at the console, for a command and
//! an SSH shell that run as them (`console_user`), asked without holding up the
//! daemon.
//!
//! `WTSQueryUserToken` asks the session manager, a service of its own, and waits
//! without a limit: on a computer whose processors belonged to other work it took
//! 12.7 s. On an async worker that stops every timer and socket of the daemon. So
//! the question goes out on a thread of its own (`console-token`), one in flight
//! for a console session, and a command or a shell waits [`WAIT`] for it at most.
//!
//! - **Only a question asked after the caller's answers it** (`one_in_flight`).
//!   A token of a moment ago can be that of a person who has signed out since.
//! - **No answer in time is a refusal** that says to try again, and never another
//!   identity. The question stays out, on its one thread, and what it still
//!   brings back is closed.
//! - **The console must still be where it was.** It can go to another person
//!   while the question is out, and what runs then would be the one who left.
//! - **No token is kept.** Whoever asked has the only handles, so a person who
//!   signs out is not held by this daemon.

use std::sync::Arc;
use std::time::Duration;

use tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN as TRY_AGAIN;

use super::supervisor::{self, OwnedHandle};
use crate::one_in_flight::{Asked, OneInFlightPerKey};

/// How long a command or a shell waits for the token: as long as a recording
/// waits to learn who is there (`recording::launch::console`). A healthy call is
/// a few milliseconds.
const WAIT: Duration = Duration::from_secs(3);

/// Why there is no token to run with. Each caller has its own words for the
/// first three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoToken {
    /// No session is attached to the console.
    NoConsole,
    /// Nobody is signed in at the console, which is this session.
    Nobody { session: u32 },
    /// Windows refused the call, and what it said.
    Refused(String),
    /// Not known now, in words for the person who asked: try again.
    NotTold(String),
}

/// What a question brought back: a token, nobody, or a refusal.
type Answer<T> = Result<Option<Arc<T>>, String>;
type Questions<T> = OneInFlightPerKey<u32, Answer<T>>;

/// The console session, and the token of the person signed in to it.
///
/// SYSTEM only: under any other account Windows refuses the call.
pub(crate) async fn of_the_person_at_the_console() -> Result<(u32, Arc<OwnedHandle>), NoToken> {
    static QUESTIONS: Questions<OwnedHandle> = Questions::new("console-token");
    ask(
        &QUESTIONS,
        WAIT,
        supervisor::active_console_session_id,
        supervisor::query_user_token,
    )
    .await
}

/// [`of_the_person_at_the_console`], over `console`, which session is attached to
/// the console (a read that asks nobody), and `token`, the question.
async fn ask<T: Send + Sync + 'static>(
    questions: &'static Questions<T>,
    wait: Duration,
    console: impl Fn() -> Option<u32>,
    token: impl FnOnce(u32) -> anyhow::Result<Option<T>> + Send + 'static,
) -> Result<(u32, Arc<T>), NoToken> {
    let session = console().ok_or(NoToken::NoConsole)?;
    let question = move || {
        token(session)
            .map(|token| token.map(Arc::new))
            .map_err(|e| e.to_string())
    };
    let token = match questions.ask(session, wait, question).await {
        Asked::Answer(Ok(Some(token))) => token,
        Asked::Answer(Ok(None)) => return Err(NoToken::Nobody { session }),
        Asked::Answer(Err(why)) => return Err(NoToken::Refused(why)),
        Asked::Failed(why) => return Err(not_told(&why)),
        Asked::OutOfTime => {
            return Err(not_told(&format!("Windows gave no answer within {wait:?}")));
        }
    };
    if console() != Some(session) {
        return Err(not_told("the screen went to another session meanwhile"));
    }
    Ok((session, token))
}

fn not_told(why: &str) -> NoToken {
    tracing::warn!(
        why,
        "console_user: who is signed in at the console is not known, so nothing runs as them"
    );
    NoToken::NotTold(format!("{TRY_AGAIN} ({why})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    /// A token that says when its last handle is closed.
    struct Token(mpsc::Sender<()>);
    impl Drop for Token {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    fn questions() -> &'static Questions<Token> {
        Box::leak(Box::new(Questions::new("console-token-t")))
    }
    fn at(session: u32) -> impl Fn() -> Option<u32> {
        move || Some(session)
    }
    const LONG: Duration = Duration::from_secs(20);

    /// The daemon goes on while Windows takes its time: on its one worker a timer
    /// of 10 ms runs, and it would not run once if the question stood on it.
    #[tokio::test(flavor = "current_thread")]
    async fn the_daemon_goes_on_while_windows_takes_its_time() {
        const TOOK: Duration = Duration::from_millis(600);
        let (closed, _open) = mpsc::channel();
        let ticks = Arc::new(AtomicUsize::new(0));
        let counted = ticks.clone();
        let timer = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                counted.fetch_add(1, Ordering::Relaxed);
            }
        });
        let (session, _token) = ask(questions(), LONG, at(3), move |session| {
            assert_eq!(session, 3);
            std::thread::sleep(TOOK);
            Ok(Some(Token(closed)))
        })
        .await
        .expect("a token");
        timer.abort();
        assert_eq!(session, 3);
        let ticks = ticks.load(Ordering::Relaxed);
        assert!(ticks >= 5, "the worker stood still: {ticks} ticks");
    }

    /// No answer in time refuses and says to try again. The question stays the one
    /// that is out, and the token it brings back at last is closed.
    #[tokio::test]
    async fn no_answer_in_time_is_a_refusal_and_a_late_token_is_closed() {
        const SHORT: Duration = Duration::from_millis(200);
        let questions = questions();
        let (closed, open) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<()>();
        let asked = Instant::now();
        let first = ask(questions, SHORT, at(1), move |_| {
            let _ = answers.recv_timeout(Duration::from_secs(5));
            Ok(Some(Token(closed)))
        });
        let refused = first.await.err().expect("no answer yet");
        assert!(asked.elapsed() < LONG, "it waited for the answer");
        let NoToken::NotTold(words) = refused else {
            panic!("{refused:?}");
        };
        assert!(words.starts_with(TRY_AGAIN), "{words}");
        assert!(words.contains("200ms"), "{words}");

        let second = ask(questions, SHORT, at(1), |_| panic!("a second question"));
        assert!(matches!(second.await, Err(NoToken::NotTold(_))));
        assert_eq!(questions.keys_in_flight(), 1);

        answer.send(()).unwrap();
        open.recv_timeout(LONG).expect("the late token is closed");
    }

    /// Whoever asked has the only handles: nothing here keeps a person's token.
    #[tokio::test]
    async fn no_token_is_kept() {
        let (closed, open) = mpsc::channel();
        let (_, token) = ask(questions(), LONG, at(1), move |_| Ok(Some(Token(closed))))
            .await
            .expect("a token");
        assert!(open.try_recv().is_err(), "closed under its owner");
        drop(token);
        open.recv_timeout(LONG).expect("the token is closed");
    }

    /// The console went to somebody else while the question was out: the token is
    /// the one who left's, and nothing runs with it.
    #[tokio::test]
    async fn a_console_that_moved_meanwhile_is_a_refusal() {
        for then in [Some(2), None] {
            let (closed, open) = mpsc::channel();
            let reads = AtomicUsize::new(0);
            let console = || match reads.fetch_add(1, Ordering::Relaxed) {
                0 => Some(1),
                _ => then,
            };
            let refused = ask(questions(), LONG, console, move |_| Ok(Some(Token(closed))))
                .await
                .err();
            assert!(
                matches!(&refused, Some(NoToken::NotTold(words)) if words.starts_with(TRY_AGAIN)),
                "{refused:?}"
            );
            open.recv_timeout(LONG).expect("the token is closed");
        }
    }

    /// Two sessions asked about at the same moment: each caller gets the token of
    /// the person at the session it asked for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_sessions_at_once_never_share_a_token() {
        static QUESTIONS: Questions<u32> = Questions::new("console-token-t");
        let of = |session| {
            ask(&QUESTIONS, LONG, at(session), |session| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(Some(session))
            })
        };
        for _ in 0..20 {
            let (a, b, c) = tokio::join!(of(1), of(2), of(1));
            for (got, want) in [(a, 1), (b, 2), (c, 1)] {
                let (session, token) = got.expect("a token");
                assert_eq!((session, *token), (want, want), "somebody else's token");
            }
        }
    }

    /// What Windows answers at once keeps its meaning, which each caller has its
    /// own words for.
    #[tokio::test]
    async fn an_answer_keeps_its_meaning() {
        let nowhere = ask(questions(), LONG, || None, |_| panic!("nothing to ask of"));
        assert_eq!(nowhere.await.err(), Some(NoToken::NoConsole));
        let nobody = ask(questions(), LONG, at(4), |_| Ok(None));
        assert_eq!(nobody.await.err(), Some(NoToken::Nobody { session: 4 }));
        let refused = ask(questions(), LONG, at(4), |_| anyhow::bail!("err 1314"));
        assert_eq!(
            refused.await.err(),
            Some(NoToken::Refused("err 1314".into()))
        );
        let broke = ask(questions(), LONG, at(4), |_| panic!("a planted panic"));
        assert!(matches!(broke.await.err(), Some(NoToken::NotTold(w)) if w.contains("planted")));
    }
}
