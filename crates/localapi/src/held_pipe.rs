// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 (FR-171) — the new daemon's status, while another process still holds
//! the local pipe.
//!
//! After a restart on a busy Windows computer an old daemon that is still
//! leaving can hold `\\.\pipe\roomler` for minutes. Until it is gone the new
//! daemon has no pipe of its own, and `roomler status` would wait for an answer
//! that nobody gives. So the new daemon answers ONE question, [`Request::Status`],
//! on a second pipe, and `roomler status` looks there when the local pipe gives
//! no answer.
//!
//! **The daemon's half** ([`SecondPipe`]). Only a daemon that runs as SYSTEM has
//! one. It opens when the local pipe has been refused for 2 s and closes as soon
//! as the local pipe is this daemon's, so a start with nobody in the way opens
//! none. It has two names, because two old daemons can be leaving at once and
//! the younger of them may still hold the first. The names lie below a prefix
//! where Windows lets only administrators and SYSTEM create a pipe.
//!
//! **What it answers.** `Status`, and a refusal to everything else: no other
//! request reaches a handler. One question a connection, 4 KB, four connections
//! at a time. A client has 5 s to ask and 5 s to take the answer. What the daemon
//! needs between the two does not count against it.
//!
//! **The client's half** ([`find_status`]). The local pipe is asked first and
//! alone for a second, then the second one beside it. On such a computer a daemon
//! can need 8 s and more for each answer, so neither ends the other's open
//! question. The second pipe is kept only where its owner is SYSTEM.
//! Its answer is for a person to read, and for a caller that waits for a restart
//! ([`RestartProbe::Beside`]); no program takes anything else from it.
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

use crate::{DaemonInstance, NodeStatus, RestartProbe, connect};
#[cfg(any(windows, test))]
use crate::{LocalApiState, Request, Response};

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

/// What a caller that needs the local pipe itself is told when its wait for a
/// restart ends and the new daemon (`pid`) still does not have it.
pub(crate) fn still_held_words(pid: Option<u32>, within: Duration) -> String {
    let pid = pid.map_or_else(String::new, |p| format!(" (pid {p})"));
    format!(
        "the new daemon runs{pid}, but after {} s another process, mostly an older Roomler that \
         is still leaving, still holds its local pipe",
        within.as_secs()
    )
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

/// One probe of the daemon while a caller waits for a restart
/// ([`crate::wait_for_restart`]), and `rest` is what is left of that wait. On
/// Windows the look ends with it ([`Bounds::for_a_probe`]).
pub(crate) async fn probe(rest: Duration) -> RestartProbe {
    #[cfg(windows)]
    let found = look_on_windows(&Bounds::for_a_probe(rest), || {}).await;
    #[cfg(not(windows))]
    let found = {
        let _ = rest;
        find_status(|| {}).await
    };
    probed(found)
}

/// What a look for the status says about a restart.
fn probed(found: std::io::Result<StatusFound>) -> RestartProbe {
    match found {
        Ok(f) if f.beside => RestartProbe::Beside(DaemonInstance::of(&f.status)),
        Ok(f) => RestartProbe::Up(DaemonInstance::of(&f.status)),
        // No pipe (Windows), no socket file or nothing listening on it (unix,
        // where an exited daemon can leave the file behind).
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            RestartProbe::Gone
        }
        Err(_) => RestartProbe::Busy,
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
    /// For a caller whose own wait ends in `rest`, and the look with it. Nothing
    /// shorter: a look that ends drops the question that is open, so a daemon
    /// that needs longer for each answer would never count as back.
    fn for_a_probe(rest: Duration) -> Self {
        Self {
            end: rest,
            ..Self::FOR_A_PERSON
        }
    }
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

/// How long the local pipe is refused before the second one opens: the first
/// refusal at or after this opens it. Without a load an old daemon's pipe was free
/// 1.7 s after its end at the latest (FR-171), so an ordinary restart never gets
/// there.
#[cfg(windows)]
const OPENS_AFTER: Duration = Duration::from_secs(2);

/// How many questions are answered at a time.
#[cfg(windows)]
const AT_A_TIME: usize = 4;

/// How long a client may take to ask, and again to take the answer and close:
/// one that does neither would keep its place. What the daemon itself needs
/// between the two is not the client's doing and does not count here.
#[cfg(any(windows, test))]
const CLIENT_WITHIN: Duration = Duration::from_secs(5);

/// How long the daemon may need for its status: after the longest look nobody
/// waits for it any more.
#[cfg(any(windows, test))]
const STATUS_WITHIN: Duration = LONGEST_LOOK;

/// The longest question. `{"t":"status"}` has 14 bytes.
#[cfg(any(windows, test))]
const QUESTION_BYTES: u64 = 4096;

/// The refusal of every request but `Status`.
#[cfg(any(windows, test))]
const ONLY_THE_STATUS: &str = "only the status is answered here: another process still holds this \
                               daemon's local pipe, and every other request needs that one";

/// The second pipe's access list: its owner in full, administrators and the
/// people who are signed in reading and writing data only
/// (`crate::PIPE_CLIENT_ACCESS`), at medium integrity.
#[cfg(windows)]
fn second_pipe_sddl(owner: &str) -> String {
    format!("O:{owner}D:(A;;GA;;;{owner})(A;;0x12008b;;;BA)(A;;0x12008b;;;IU)S:(ML;;NW;;;ME)")
}

/// A second pipe a daemon may open: its names, and who it belongs to.
#[cfg(windows)]
pub(crate) struct SecondPipe {
    names: [String; 2],
    /// As `S-1-…` text. Only a daemon that runs as this account opens it.
    owner: String,
    opens_after: Duration,
    client_within: Duration,
}

/// A [`SecondPipe`] that is open. It closes when this is dropped.
#[cfg(windows)]
pub(crate) struct Beside(tokio::task::JoinHandle<()>);

#[cfg(windows)]
impl Drop for Beside {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(windows)]
impl SecondPipe {
    /// The product's.
    pub(crate) fn of_the_daemon() -> Self {
        Self {
            names: SECOND_PIPE_NAMES.map(String::from),
            owner: SECOND_PIPE_OWNER.into(),
            opens_after: OPENS_AFTER,
            client_within: CLIENT_WITHIN,
        }
    }

    /// Is it time for it, `refused` after the local pipe's first refusal?
    pub(crate) fn is_due(&self, refused: Duration) -> bool {
        refused >= self.opens_after
    }

    /// The local pipe has just been refused once more.
    pub(crate) fn begin(self, state: std::sync::Arc<dyn LocalApiState>) -> Beside {
        Beside(tokio::spawn(async move {
            if crate::own_account_sid().as_deref() == Some(self.owner.as_str()) {
                self.serve(&state).await;
            }
        }))
    }

    /// Open it and answer on it, until this future is dropped. Where it cannot be
    /// opened there is none, with one line in the log, and it is tried again as
    /// often as the local pipe is.
    async fn serve(&self, state: &std::sync::Arc<dyn LocalApiState>) {
        let mut said = false;
        loop {
            match self.open() {
                Ok((name, first)) => {
                    tracing::info!(
                        pipe = name,
                        "localapi: the status can be read on a second pipe until the local pipe \
                         is this daemon's"
                    );
                    self.accept(name, first, state).await;
                }
                Err(e) if !said => tracing::warn!(
                    error = %e,
                    "localapi: no second pipe for the status; it can be read once the local pipe \
                     is this daemon's"
                ),
                Err(_) => {}
            }
            said = true;
            sleep(crate::PIPE_BIND_LATER).await;
        }
    }

    /// The first of the two names that nobody has. Never an addition to a pipe
    /// that is there already.
    fn open(&self) -> std::io::Result<(&str, tokio::net::windows::named_pipe::NamedPipeServer)> {
        let first = self.create(&self.names[0], true);
        match first {
            Ok(pipe) => Ok((&self.names[0], pipe)),
            Err(_) => Ok((&self.names[1], self.create(&self.names[1], true)?)),
        }
    }

    /// One listening end of `name`.
    fn create(
        &self,
        name: &str,
        first: bool,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let mut security = crate::PipeSecurity::new(&second_pipe_sddl(&self.owner))?;
        // SAFETY: `security` outlives the call, and the OS copies the descriptor.
        unsafe {
            tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(first)
                // One more than are answered at a time: the one that listens.
                .max_instances(AT_A_TIME + 1)
                .create_with_security_attributes_raw(name, security.as_ptr())
        }
    }

    /// Answer on `name`. One end always listens or waits to, so the name stays
    /// this daemon's for as long as this runs.
    async fn accept(
        &self,
        name: &str,
        first: tokio::net::windows::named_pipe::NamedPipeServer,
        state: &std::sync::Arc<dyn LocalApiState>,
    ) {
        const RETRY: Duration = Duration::from_millis(200);
        let mut listening = first;
        // Its tasks end with it.
        let mut answering = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                came = listening.connect(), if answering.len() < AT_A_TIME => {
                    let next = loop {
                        match self.create(name, false) {
                            Ok(next) => break next,
                            Err(e) => {
                                tracing::debug!(error = %e, "localapi: the second pipe waits for its next end");
                                sleep(RETRY).await;
                            }
                        }
                    };
                    let asked = std::mem::replace(&mut listening, next);
                    match came {
                        Ok(()) => {
                            let (state, within) = (state.clone(), self.client_within);
                            answering.spawn(async move { answer_one(asked, &*state, within).await });
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "localapi: a client of the second pipe did not connect");
                            sleep(RETRY).await;
                        }
                    }
                }
                _ = answering.join_next(), if !answering.is_empty() => {}
            }
        }
    }
}

/// One question and its answer: the status, or the refusal. No other request
/// reaches the daemon from here. The client has `within` to ask, and again to
/// take the answer and close.
#[cfg(any(windows, test))]
async fn answer_one<T>(
    stream: T,
    state: &dyn LocalApiState,
    within: Duration,
) -> std::io::Result<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let (rd, mut wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::new(rd.take(QUESTION_BYTES));
    let mut question = Vec::new();
    timeout(within, rd.read_until(b'\n', &mut question)).await??;
    if question.last() != Some(&b'\n') {
        // Nothing was asked, or it was too long.
        return Ok(());
    }
    let answer = match serde_json::from_slice::<Request>(&question) {
        Ok(Request::Status) => {
            let status = timeout(STATUS_WITHIN, state.status_view()).await?;
            Response::Status(Box::new(status))
        }
        _ => Response::Error {
            message: ONLY_THE_STATUS.into(),
        },
    };
    let mut out = serde_json::to_vec(&answer).map_err(std::io::Error::other)?;
    out.push(b'\n');
    let taken = async {
        wr.write_all(&out).await?;
        wr.flush().await?;
        // The client closes when it has read the answer. What else it sends is
        // not read as a question.
        let mut rest = rd.into_inner().into_inner();
        rest.read(&mut [0u8; 1]).await.map(drop)
    };
    timeout(within, taken).await?
}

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
