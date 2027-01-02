// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 (FR-171) — the new daemon's status, while another process still holds
//! the local pipe.
//!
//! After a restart on a busy Windows computer an old daemon that is still
//! leaving can hold `\\.\pipe\roomler` for minutes. Until it is gone the new
//! daemon has no pipe of its own, and `roomler status` would wait for an answer
//! that nobody gives. `roomler status` asks the local pipe first and alone for a
//! second, and then a second pipe beside it, where such a daemon answers its
//! status. On such a computer a daemon can need 8 s and more for each answer, so
//! neither ends the other's open question. The second pipe is kept only where its
//! owner is SYSTEM, and its answer is for a person to read; no program takes
//! anything from it.
//!
//! On Linux and macOS there is none of this: a new daemon replaces the socket
//! file, so the name leads to it at once.

#[cfg(any(windows, test))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(any(windows, test))]
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};

use crate::{NodeStatus, connect};

/// What [`find_status`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusFound {
    pub status: NodeStatus,
    /// It came over the second pipe: this daemon runs, and another process holds
    /// the local one.
    pub beside: bool,
}

impl StatusFound {
    /// What a person is told beside such a status, and `None` beside every other.
    pub fn note(&self, now_ms: u64) -> Option<String> {
        self.beside.then(|| {
            let runs_for = self
                .status
                .started_at_ms
                .map(|at| Duration::from_millis(now_ms.saturating_sub(at)));
            held_words(runs_for)
        })
    }
}

/// How long the local pipe may be another process's before a restart of Windows
/// is named as the way out.
const HELD_LONG: Duration = Duration::from_secs(5 * 60);

/// What it means that a daemon has no local pipe yet, for a person. `runs_for`
/// is that daemon's age, and it has been so for as long as it runs.
pub fn held_words(runs_for: Option<Duration>) -> String {
    let mut words = String::from(
        "the daemon runs, but another process, mostly an older Roomler that is still leaving, \
         holds its local pipe. Only the status can be read now. Commands that change something \
         work once that process is gone.",
    );
    if let Some(long) = runs_for.filter(|d| *d >= HELD_LONG) {
        words.push_str(&format!(
            " It has been so for {} minutes: restarting Windows ends it.",
            long.as_secs() / 60
        ));
    }
    words
}

/// The daemon's status, for a person who asks for it. `waits` is called once,
/// when no answer has come after 5 s. On Windows the look ends after 60 s with
/// [`std::io::ErrorKind::TimedOut`]; everywhere else there is one endpoint, asked
/// as [`connect`] and `Client::status` ask it.
pub async fn find_status(waits: impl FnOnce()) -> std::io::Result<StatusFound> {
    #[cfg(windows)]
    {
        look_on_windows(&Bounds::FOR_A_PERSON, waits).await
    }
    #[cfg(not(windows))]
    {
        let _ = waits;
        ask_local().await.map(|status| StatusFound {
            status,
            beside: false,
        })
    }
}

/// One `Status` over the local endpoint.
async fn ask_local() -> std::io::Result<NodeStatus> {
    connect().await?.status().await
}

// ---- The look: the local pipe and the second one, side by side -------------

/// The longest look for the status: a person's, and on Windows no caller that
/// waits for a restart waits longer.
#[cfg(any(windows, test))]
const LONGEST_LOOK: Duration = Duration::from_secs(60);

/// How long a look for the status waits, and for what.
#[cfg(any(windows, test))]
struct Bounds {
    /// The local pipe has this long alone.
    alone: Duration,
    /// Between a pipe's question that came to nothing and its next one.
    again: Duration,
    /// When the person is told that the look still waits.
    says: Duration,
    /// The look's end.
    end: Duration,
}

#[cfg(any(windows, test))]
impl Bounds {
    /// 60 s, because on a very busy computer a daemon can take long to answer,
    /// and that is no error.
    const FOR_A_PERSON: Self = Self {
        alone: Duration::from_secs(1),
        again: Duration::from_secs(1),
        says: Duration::from_secs(5),
        end: LONGEST_LOOK,
    };
}

/// The look itself: two askers side by side, and neither ends the other's open
/// question. `local` asks the local pipe once, `second(n)` the second pipe's
/// `n`-th name. The first answer wins, the local pipe's if both are there.
///
/// - The local pipe is asked alone for [`Bounds::alone`], or until it refuses.
/// - A local pipe that is there and where nobody answers, silent or busy, is
///   waited for to the look's end.
/// - Any other refusal of it stands as soon as the second pipe is not there
///   either.
#[cfg(any(windows, test))]
async fn look<L, LF, S, SF>(
    local: L,
    second: S,
    bounds: &Bounds,
    waits: impl FnOnce(),
) -> std::io::Result<StatusFound>
where
    L: Fn() -> LF,
    LF: std::future::Future<Output = std::io::Result<NodeStatus>>,
    S: Fn(usize) -> SF,
    SF: std::future::Future<Output = std::io::Result<NodeStatus>>,
{
    // To the second asker: now. To the first: the second pipe is not there.
    let (ask_now, not_there) = (Notify::new(), Notify::new());
    let asks_the_local_one = async {
        let mut last_word = false;
        loop {
            let answer = local().await;
            ask_now.notify_one();
            last_word = match answer {
                Ok(status) => return Ok(status),
                // It is there and nobody answers on it, as if it were silent.
                Err(e) if is_busy(&e) => {
                    sleep(bounds.again).await;
                    false
                }
                Err(e) if last_word => return Err(e),
                // Where the second pipe is not there either, it is asked once
                // more: a daemon takes the local pipe BEFORE it closes the second.
                Err(_) => timeout(bounds.again, not_there.notified()).await.is_ok(),
            };
        }
    };
    let asks_the_second_one = async {
        let _ = timeout(bounds.alone, ask_now.notified()).await;
        loop {
            if let Some(status) = ask_both_names(&second, bounds.again).await {
                return status;
            }
            not_there.notify_waiters();
            let _ = timeout(bounds.again, ask_now.notified()).await;
        }
    };
    let tells_the_person = async {
        sleep(bounds.says).await;
        waits();
        std::future::pending().await
    };
    let (status, beside) = tokio::select! {
        biased;
        answer = asks_the_local_one => (answer?, false),
        status = asks_the_second_one => (status, true),
        () = sleep(bounds.end) => return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "no answer within {} s. The local pipe is there and nobody answers on it: mostly \
                 an older Roomler that is still leaving holds it, or this computer is very busy",
                bounds.end.as_secs()
            ),
        )),
        never = tells_the_person => never,
    };
    Ok(StatusFound { status, beside })
}

/// Is the pipe there, with all its ends taken (`ERROR_PIPE_BUSY`)?
#[cfg(any(windows, test))]
fn is_busy(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(231)
}

/// Both names of the second pipe, until one answers, and `None` as soon as
/// neither is there. The question to a name that is there stays open, while the
/// other name is asked again and again.
#[cfg(any(windows, test))]
async fn ask_both_names<S, SF>(second: &S, again: Duration) -> Option<NodeStatus>
where
    S: Fn(usize) -> SF,
    SF: std::future::Future<Output = std::io::Result<NodeStatus>>,
{
    let there = &[AtomicBool::new(true), AtomicBool::new(true)];
    let name = |n: usize| async move {
        loop {
            there[n].store(true, Ordering::Relaxed);
            match second(n).await {
                Ok(status) => return Some(status),
                Err(e) => there[n].store(is_busy(&e), Ordering::Relaxed),
            }
            if there.iter().all(|t| !t.load(Ordering::Relaxed)) {
                return None;
            }
            sleep(again).await;
        }
    };
    tokio::select! {
        found = name(0) => found,
        found = name(1) => found,
    }
}

/// [`look`] on this computer's own pipes.
#[cfg(windows)]
async fn look_on_windows(bounds: &Bounds, waits: impl FnOnce()) -> std::io::Result<StatusFound> {
    let second = |n: usize| ask_second(SECOND_PIPE_NAMES[n], SECOND_PIPE_OWNER);
    look(ask_local, second, bounds, waits).await
}

// ---- The second pipe -------------------------------------------------------

/// The second pipe's two names. Windows lets only administrators and SYSTEM
/// create a pipe below this prefix.
#[cfg(windows)]
const SECOND_PIPE_NAMES: [&str; 2] = [
    r"\\.\pipe\ProtectedPrefix\Administrators\Roomler\status-1",
    r"\\.\pipe\ProtectedPrefix\Administrators\Roomler\status-2",
];

/// The one account that owns the second pipe, and the one a client keeps it for.
#[cfg(windows)]
const SECOND_PIPE_OWNER: &str = crate::SYSTEM_SID;

/// One `Status` over the second pipe `name`, kept only where its owner is
/// `owner`: that is asked before anything is sent.
#[cfg(windows)]
async fn ask_second(name: &str, owner: &str) -> std::io::Result<NodeStatus> {
    let pipe = crate::open_pipe_client(name).await?;
    let (has, _) = crate::pipe_owner(&pipe)?;
    if has != owner {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{name} belongs to {has}, not to {owner}, so it was not asked"),
        ));
    }
    crate::Client::over(pipe).status().await
}

#[cfg(test)]
mod tests;
