// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5554 — what a start says of the run before it.
//!
//! The crash bookkeeping (`config::previous_run`) judges a run's first five
//! minutes: after them its mark is off, and a daemon that is ended from outside
//! later reads as one that stopped in order. So the device came back and nobody
//! was told why it had gone.
//!
//! Each run keeps a small note beside the config, `last-run.json`: its process,
//! its boot, when it last wrote the note, the last `roomler exec` command it was
//! handed (the id and the time, never the text and never the caller), and its own
//! word that it was leaving. The next start reads it before it writes its own:
//!
//! | The note | The word ([`LastRunEnd`]) |
//! |---|---|
//! | is not there, or does not read | `unknown` |
//! | has the run's own word: a stop, an update, a restart, a removal, an error that ended the loop | `in-order` |
//! | has none, and the service host says it was no failure (`--prior-end`) | `in-order` |
//! | is of another boot | `with-the-os` |
//! | is older than the log: another run was in between ([`BEAT`]) | `unknown` |
//! | has none, and there is a crash record of that run | `crash-record` |
//! | has none | `no-word` |
//!
//! The last two are a WARN in the log and a line of `roomler status`. ⚠️ Neither
//! names a cause: a kill from outside, a crash too hard to leave a record and a
//! computer out of memory look the same from here.
//!
//! ⚠️ **A wrong note causes a wrong sentence and nothing else.** Nothing that
//! counts crashes, rolls a version back, restarts or grants reads it. An install
//! of one person keeps it in that person's folder, where that person may write
//! it; what is read from it is bounded and checked ([`read`], [`exec_id`]).
//!
//! ⚠️ **The file is one thread's**, and no thread of the runtime ever waits for
//! it. A command waits for its own note at most [`EXEC_WAIT`], and an exit at most
//! [`END_WAIT`]: a disk that does not answer costs a command half a second, and
//! the device nothing.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use roomler_ai_remote_control::models::{AgentCrashPayload, CrashReason};
use roomler_node_core::logging::utc_second;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tunnel_core::localapi::{LastExec, LastRunEnd};

/// The note, beside the config the daemon runs from, as `restart-request.json` is.
pub const NOTE_FILE: &str = "last-run.json";

/// How often a run says in its note that it is still there. Two things read it: how
/// late the run is known to have lived, and whether the log was written by another
/// run since. A release from before the note leaves the note as it finds it, so a
/// device that went back to one, ran it for days and came here again would otherwise
/// be told of a command from before all that.
const BEAT: Duration = Duration::from_secs(5 * 60);

/// Beside one [`BEAT`], what the log may be younger than the note: a beat that came
/// late, and the lines a failed start leaves.
const SLACK: Duration = Duration::from_secs(60);

/// A panic ends a task, not always the daemon. One this long before the last sign of
/// the run, or longer, did not end it.
const PANIC_NEAR: Duration = Duration::from_secs(60);

/// How long a command waits until its note is on the disk.
pub const EXEC_WAIT: Duration = Duration::from_millis(500);

/// How long an exit waits for the run's own word.
const END_WAIT: Duration = Duration::from_millis(500);

/// How long a start waits for the word on the run before it. The crash records go
/// to the server a little later, and are then no longer here to be read.
const START_WAIT: Duration = Duration::from_secs(2);

/// More than any note of ours: a longer file is not one.
const NOTE_MAX: u64 = 4096;

/// The note of one run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    pid: u32,
    version: String,
    started_unix: u64,
    /// `boot_id::current`, where the OS can say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
    /// When the run last wrote this note.
    alive_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exec: Option<LastExec>,
    /// The run's own word that it was leaving, and when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_unix: Option<u64>,
}

/// What a start knows beside the note.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    /// This process's start, unix seconds.
    pub now_unix: u64,
    pub boot: Option<String>,
    /// The service host saw the last worker end, and it was no failure; or another
    /// run holds the one-row lock and restarts the daemon.
    pub host_saw_no_crash: bool,
    /// The last write to the daemon's log by any process before this one.
    pub log_written_unix: Option<u64>,
}

/// A command's id as the server mints it (24 hex digits), or any short word of that
/// kind. Anything else is no id, and is neither kept nor shown.
fn exec_id(id: &str) -> Option<String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    (!id.is_empty() && id.len() <= 64 && id.chars().all(plain)).then(|| id.to_string())
}

/// How the run of `note` ended, as this start reads it: the table above, in its
/// order. `records` is asked only where the crash records decide.
fn judge(
    note: Option<&Note>,
    seen: &Seen,
    records: impl FnOnce() -> Vec<AgentCrashPayload>,
) -> LastRunEnd {
    let Some(note) = note else {
        return LastRunEnd::of(LastRunEnd::UNKNOWN);
    };
    if note.ended_unix.is_some() || seen.host_saw_no_crash {
        return LastRunEnd::of(LastRunEnd::IN_ORDER);
    }
    match (&note.boot, &seen.boot) {
        (Some(then), Some(now)) if then != now => {
            return LastRunEnd::of(LastRunEnd::WITH_THE_OS);
        }
        (Some(_), Some(_)) => {}
        // Here a doubt is silent. The crash count decides the other way, because
        // there a crash loop must not hide.
        _ => return LastRunEnd::of(LastRunEnd::UNKNOWN),
    }
    let alive = note.alive_unix.max(note.started_unix);
    let Some(log) = seen
        .log_written_unix
        .filter(|log| *log <= alive + BEAT.as_secs() + SLACK.as_secs())
    else {
        return LastRunEnd::of(LastRunEnd::UNKNOWN);
    };
    // A clock that was set back must not turn the two round.
    let from = alive.max(log).min(seen.now_unix);
    let record = records().iter().find_map(|r| {
        let at = u64::try_from(r.crashed_at_unix).ok()?;
        if at < note.started_unix {
            return None;
        }
        let near = at + PANIC_NEAR.as_secs() >= from;
        let its_own = r.pid == note.pid;
        match r.reason {
            CrashReason::WatchdogStall if its_own => Some(LastRunEnd::STALL),
            CrashReason::Panic if its_own && near => Some(LastRunEnd::PANIC),
            // The service's record of a worker's exit: it carries the service's pid.
            CrashReason::SupervisorDetected if near => Some(LastRunEnd::SERVICE),
            _ => None,
        }
    });
    LastRunEnd {
        from_unix: Some(from),
        to_unix: Some(seen.now_unix),
        exec: note
            .exec
            .as_ref()
            .and_then(|exec| exec_id(&exec.request_id).map(|_| exec.clone())),
        record: record.map(str::to_string),
        ..LastRunEnd::of(if record.is_some() {
            LastRunEnd::CRASH_RECORD
        } else {
            LastRunEnd::NO_WORD
        })
    }
}

/// The note at `path`. `None` for one that is not there, is longer than a note, does
/// not parse, or that another program has open for longer than a moment.
fn read(path: &Path) -> Option<Note> {
    use std::io::Read as _;
    let text = || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        roomler_node_core::logging::open_to_read(path)?
            .take(NOTE_MAX + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    match text() {
        Ok(bytes) if bytes.len() as u64 > NOTE_MAX => {
            tracing::debug!("#5554: the last run's note is longer than a note; not read");
            None
        }
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(note) => Some(note),
            Err(e) => {
                tracing::debug!(error = %e, "#5554: the last run's note does not parse");
                None
            }
        },
        Err(e) => {
            tracing::debug!(error = %e, "#5554: no note of the last run was read");
            None
        }
    }
}

/// The start's line about the run before it.
fn say(end: &LastRunEnd) {
    let at = |t: Option<u64>| t.map_or_else(|| "-".to_string(), utc_second);
    let (from, to) = (at(end.from_unix), at(end.to_unix));
    let (exec, exec_at) = end.exec.as_ref().map_or(("-", "-".to_string()), |e| {
        (&*e.request_id, utc_second(e.at_unix))
    });
    match end.how.as_str() {
        LastRunEnd::NO_WORD => tracing::warn!(
            %from, %to, last_exec = exec, last_exec_at = %exec_at,
            "the run before this one ended without a word: no stop was asked for, and there is \
             no crash record (#5554)"
        ),
        LastRunEnd::CRASH_RECORD => tracing::warn!(
            %from, %to, record = end.record.as_deref().unwrap_or("-"),
            last_exec = exec, last_exec_at = %exec_at,
            "the run before this one did not end in order, and there is a crash record of it (#5554)"
        ),
        LastRunEnd::UNKNOWN => {
            tracing::debug!("nothing here says how the run before this one ended (#5554)")
        }
        how => tracing::info!(how, "how the run before this one ended (#5554)"),
    }
}

enum Ask {
    Exec(LastExec, oneshot::Sender<()>),
    Ended(mpsc::Sender<()>),
}

/// The run's note, and what the start made of the one before it.
struct LastRun {
    asks: mpsc::Sender<Ask>,
    before: Arc<OnceLock<LastRunEnd>>,
}

/// Writes the whole note, or says why not.
type Write = Box<dyn FnMut(&[u8]) -> Result<(), String> + Send>;

/// What the note's thread works with: the real ones, or a test's own.
struct With {
    read: Box<dyn FnOnce() -> Option<Note> + Send>,
    records: Box<dyn FnOnce() -> Vec<AgentCrashPayload> + Send>,
    write: Write,
    beat: Duration,
}

impl LastRun {
    /// Starts the note's thread. It judges the last run, keeps the word, and writes
    /// this run's note; `judged` hears once the word is there.
    fn start(seen: Seen, mut with: With) -> std::io::Result<(Self, oneshot::Receiver<()>)> {
        let (asks, asked) = mpsc::channel();
        let (done, judged) = oneshot::channel();
        let before = Arc::new(OnceLock::new());
        let word = before.clone();
        std::thread::Builder::new()
            .name("last-run-note".into())
            .spawn(move || {
                let end = judge((with.read)().as_ref(), &seen, with.records);
                say(&end);
                let _ = word.set(end);
                let _ = done.send(());
                let note = Note {
                    pid: std::process::id(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    started_unix: seen.now_unix,
                    boot: seen.boot,
                    alive_unix: seen.now_unix,
                    ..Note::default()
                };
                keep(note, &asked, &mut with.write, with.beat);
            })?;
        Ok((Self { asks, before }, judged))
    }

    /// See [`exec_given`].
    async fn exec_given(&self, request_id: &str, wait: Duration) {
        let Some(request_id) = exec_id(request_id) else {
            return;
        };
        let (done, written) = oneshot::channel();
        let exec = LastExec {
            request_id,
            at_unix: unix_now(),
        };
        if self.asks.send(Ask::Exec(exec, done)).is_ok()
            && tokio::time::timeout(wait, written).await.is_err()
        {
            tracing::warn!(
                "the note of this command was not on the disk in time; the command goes on (#5554)"
            );
        }
    }

    /// The run leaves: asks for its word, without waiting.
    fn ended(&self) -> mpsc::Receiver<()> {
        let (done, written) = mpsc::channel();
        let _ = self.asks.send(Ask::Ended(done));
        written
    }
}

/// The note's thread: writes `note` now, at each command, at the run's end and every
/// `beat`.
fn keep(
    mut note: Note,
    asked: &mpsc::Receiver<Ask>,
    write: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    beat: Duration,
) {
    let mut said = false;
    let mut put = |note: &mut Note| {
        note.alive_unix = unix_now();
        let written = serde_json::to_vec(note)
            .map_err(|e| e.to_string())
            .and_then(|bytes| write(&bytes));
        if let Err(error) = &written
            && !std::mem::replace(&mut said, true)
        {
            tracing::warn!(%error, "this run's note could not be written (#5554)");
        }
        written.is_ok()
    };
    put(&mut note);
    let mut word_kept = false;
    loop {
        match asked.recv_timeout(beat) {
            Ok(Ask::Exec(exec, done)) => {
                note.exec = Some(exec);
                put(&mut note);
                let _ = done.send(());
            }
            Ok(Ask::Ended(done)) => {
                note.ended_unix.get_or_insert_with(unix_now);
                // Another program may have the file open for a moment.
                for _ in 0..5 {
                    word_kept = word_kept || put(&mut note);
                    if word_kept {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = done.send(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                put(&mut note);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

static HERE: OnceLock<LastRun> = OnceLock::new();

/// `run_cmd` calls this once, beside the crash bookkeeping and behind the
/// single-instance lock, and never on a view (FR-43 P3a): judge the run before this
/// one by its note beside `config_path`, say it, and open this run's own.
pub async fn open(config_path: &Path, seen: Seen) {
    if HERE.get().is_some() {
        return;
    }
    let path: PathBuf = config_path.with_file_name(NOTE_FILE);
    let machine = crate::supervision::machine_base_of(&path);
    let from = path.clone();
    let with = With {
        read: Box::new(move || read(&from)),
        records: Box::new(|| {
            crate::crash_recorder::pending_all()
                .into_iter()
                .map(|(_, record)| record)
                .collect()
        }),
        write: Box::new(move |body| {
            crate::supervision::write_whole_in(
                machine.as_deref(),
                &path,
                body,
                "last run's note",
                crate::supervision::Durable::Bytes,
            )
        }),
        beat: BEAT,
    };
    match LastRun::start(seen, with) {
        Ok((here, judged)) => {
            let _ = HERE.set(here);
            let _ = tokio::time::timeout(START_WAIT, judged).await;
        }
        Err(error) => tracing::warn!(%error, "no thread for this run's note (#5554)"),
    }
}

/// How the run before this one ended. `None` in a process that keeps no note, and for
/// a moment after a start whose disk is slow.
pub fn before() -> Option<LastRunEnd> {
    HERE.get()?.before.get().cloned()
}

/// A `roomler exec` command is about to start, here or in the SYSTEM service: note its
/// id first, so that a daemon which does not live through it can name it. Returns once
/// the note is on the disk, or after [`EXEC_WAIT`]; the command runs either way.
pub async fn exec_given(request_id: &str) {
    if let Some(here) = HERE.get() {
        here.exec_given(request_id, EXEC_WAIT).await;
    }
}

/// The run has been told to leave, or leaves by itself. Waits for nothing
/// (`crate::note_stopping`, first in every arm of the run loop's end).
pub fn leaving() {
    if let Some(here) = HERE.get() {
        drop(here.ended());
    }
}

/// [`leaving`], then until that is on the disk, at most [`END_WAIT`]: for the exits
/// themselves. Never on a watchdog's way out, which is no end in order.
pub fn left() {
    if let Some(here) = HERE.get() {
        let _ = here.ended().recv_timeout(END_WAIT);
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
#[path = "last_run_tests.rs"]
mod tests;
