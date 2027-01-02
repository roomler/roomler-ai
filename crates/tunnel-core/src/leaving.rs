// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — the daemon before this one, while Windows has not finished ending it.
//!
//! On a busy computer an ended process can keep what it had for a minute and longer:
//! its network adapter, its UDP ports, its pipe. A daemon that asks for the adapter
//! meanwhile is refused, and one that asks for the port is given another. So the mesh of
//! the new daemon waits until the old process is gone, and everything else starts.
//!
//! **Who says so.** The service that starts the daemon: it has held the old process from
//! its birth, and it alone knows that it started the next one before that one was gone.
//! It says it in one environment variable ([`name`]), by the old process's id and its
//! time of birth, which together are never another process's. Without the variable there
//! is nobody to wait for, and nothing here does anything. A program in the daemon's place
//! that does not know the variable ignores it.
//!
//! **Who waits.** What asks for the adapter or for a port that the old daemon has:
//!
//! | what | where |
//! |---|---|
//! | each organisation's mesh: its UDP port, its join, its adapter | `overlay::runtime` |
//! | the port of an organisation's own relay | roomlerd's `relay_server` |
//! | the port that a browser on this computer asks | roomlerd's `rc_local_turn` |
//!
//! They await [`Gate::opened`]. One thread waits for the process, in one call to Windows
//! that returns when it is gone, and no thread of a runtime does.
//!
//! **For how long.** [`AT_MOST`], for a process can stay until Windows is restarted, also
//! long after its adapter was closed. From then on all of them do what they do without the
//! word: the adapter is asked for, and where it is refused it is asked for again, as often
//! as always. What asks for its port once in its life asks again when the old process is
//! gone after all ([`Gate::gone`]).
//!
//! Linux and macOS have no such word: there a process is gone when it has ended.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

use crate::env::PREFIXES;
use crate::localapi::MeshWaitStatus;

/// The variable that names who is leaving, by suffix.
const LEAVING: &str = "LEAVING";

/// The most that may be leaving at once. The service starts no third daemon beside two.
pub const MOST: usize = 2;

/// For how long the mesh waits at most. The status then says what a person can do.
pub const AT_MOST: Duration = Duration::from_secs(MeshWaitStatus::LONG_SECS);

/// The name of the variable that the service sets for the daemon it starts.
pub fn name() -> String {
    format!("{}{LEAVING}", PREFIXES[0])
}

/// A process that has ended or is about to, and is not gone yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leaving {
    pub pid: u32,
    /// When it was born, in 100 ns units since 1601, as `GetProcessTimes` gives it.
    pub born: u64,
}

/// What the variable says for `leaving`: `4711:133801234567890123`, two with a comma
/// between them. `None` for nobody, and then the variable is not set at all.
pub fn word(leaving: &[Leaving]) -> Option<String> {
    let one = |l: &Leaving| format!("{}:{}", l.pid, l.born);
    let all: Vec<String> = leaving.iter().take(MOST).map(one).collect();
    (!all.is_empty()).then(|| all.join(","))
}

/// [`word`] read back. `None` for anything else.
fn read(word: &str) -> Option<Vec<Leaving>> {
    let one = |s: &str| {
        let (pid, born) = s.split_once(':')?;
        Some(Leaving {
            pid: number(pid)?,
            born: number(born)?,
        })
    };
    let all: Option<Vec<Leaving>> = word.split(',').map(one).collect();
    all.filter(|all| all.len() <= MOST)
}

/// Digits and nothing else: `parse` alone takes a sign too.
fn number<T: std::str::FromStr>(s: &str) -> Option<T> {
    let digits = s.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| s.parse().ok()).flatten()
}

/// The word, from [`take_word`] to the first [`gate`].
static TOLD: Mutex<Option<String>> = Mutex::new(None);

/// Take the word out of the environment, so that no program this daemon starts has it.
/// Only the worker that the service starts as SYSTEM takes it: anywhere else, `counts`
/// false, it is thrown away.
///
/// ⚠️ For `main` alone, before it starts any thread: a change of the environment races
/// every reader of it.
pub fn take_word(counts: bool) {
    let name = name();
    let Some(told) = std::env::var_os(&name) else {
        return;
    };
    // SAFETY: `main` calls this before it starts any thread, as its doc asks.
    unsafe { std::env::remove_var(&name) };
    if counts {
        let told = told.to_string_lossy().into_owned();
        *TOLD.lock().unwrap_or_else(PoisonError::into_inner) = Some(told);
    }
}

/// This process's gate. The first call begins the wait, if there is one.
pub fn gate() -> Gate {
    static HERE: OnceLock<Gate> = OnceLock::new();
    HERE.get_or_init(|| {
        let told = TOLD.lock().unwrap_or_else(PoisonError::into_inner).take();
        told.map_or_else(Gate::open, |word| Gate::told(&word))
    })
    .clone()
}

/// Open once nobody is leaving any more, or once it was shut for [`AT_MOST`]. Until then
/// the mesh waits at it.
#[derive(Debug, Clone)]
pub struct Gate {
    /// The ids of those that are not gone yet. `None`: there was nobody.
    there: Option<watch::Receiver<Vec<u32>>>,
    since: Instant,
    at_most: Duration,
}

/// Who holds a [`Gate`] shut. Dropped, it opens: a gate never stays shut because the one
/// who was to open it is no more.
pub struct Holder(watch::Sender<Vec<u32>>);

/// Who is still there, for a mesh that waits or that has waited long enough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub pids: Vec<u32>,
    pub so_far: Duration,
}

impl Gate {
    /// A gate that nothing holds shut.
    pub fn open() -> Self {
        Self {
            there: None,
            since: Instant::now(),
            at_most: AT_MOST,
        }
    }

    /// A gate that is shut until its holder says that `pids` are gone, for [`AT_MOST`].
    pub fn held(pids: Vec<u32>) -> (Holder, Self) {
        Self::held_for(pids, AT_MOST)
    }

    /// [`Self::held`], for `at_most`.
    pub fn held_for(pids: Vec<u32>, at_most: Duration) -> (Holder, Self) {
        let (holder, there) = watch::channel(pids);
        let gate = Self {
            there: Some(there),
            since: Instant::now(),
            at_most,
        };
        (Holder(holder), gate)
    }

    /// The gate for what the service said. A word that names no process of its own, or
    /// none that is still there, holds nothing up.
    fn told(word: &str) -> Self {
        let Some(leaving) = read(word) else {
            warn!(
                word,
                "the service's word about the daemon before this one is not understood; the \
                 mesh starts at once"
            );
            return Self::open();
        };
        os::gate_for(&leaving)
    }

    /// Who is still there. `None` once they are gone, and not before: a gate that was shut
    /// for long enough is open beside them.
    pub fn waiting(&self) -> Option<Waiting> {
        let there = self.there.as_ref()?;
        // Asked first: the holder may go between the two, and never comes back.
        let held = there.has_changed().is_ok();
        let pids = there.borrow().clone();
        (held && !pids.is_empty()).then(|| Waiting {
            pids,
            so_far: self.since.elapsed(),
        })
    }

    pub fn is_open(&self) -> bool {
        self.waiting().is_none() || self.since.elapsed() >= self.at_most
    }

    /// Returns once it is open, at once where it is.
    pub async fn opened(&self) {
        // An error is a wait that was long enough.
        let _ = timeout_at(self.since + self.at_most, self.gone()).await;
    }

    /// Returns once nobody is there any more, however long that takes.
    pub async fn gone(&self) {
        if let Some(mut there) = self.there.clone() {
            // An error is a holder that is no more, which opens it too.
            let _ = there.wait_for(Vec::is_empty).await;
        }
    }

    /// The lines of the log about a wait: as it begins, after a minute, when it was long
    /// enough, after ten minutes, then once an hour, and as the old process is gone.
    /// Nothing for a gate that is open.
    pub async fn tell(self) {
        const MINUTE: Duration = Duration::from_secs(60);
        let hours = (1u32..).map(|n| 10 * MINUTE + n * 60 * MINUTE);
        let mut lines = [MINUTE, self.at_most, 10 * MINUTE].into_iter().chain(hours);
        let Some(first) = self.waiting() else {
            return;
        };
        info!(
            processes = ?first.pids,
            "the mesh waits: the previous Roomler process has not ended and still has the \
             network adapter. Everything else starts"
        );
        while let Some(after) = lines.next()
            && timeout_at(self.since + after, self.gone()).await.is_err()
            && let Some(now) = self.waiting()
        {
            let (processes, secs) = (now.pids, now.so_far.as_secs());
            if after < self.at_most {
                warn!(
                    ?processes,
                    secs, "the mesh still waits for the previous Roomler process"
                );
            } else if after == self.at_most {
                warn!(
                    ?processes,
                    secs,
                    "the previous Roomler process has not ended, and the mesh waits for it no \
                     longer: it asks for the network adapter now, and again for as long as that \
                     is refused. If the mesh does not come up, restart Windows"
                );
            } else {
                warn!(
                    ?processes,
                    secs, "the previous Roomler process has still not ended"
                );
            }
        }
        let took = self.since.elapsed();
        let secs = took.as_secs();
        if took < self.at_most {
            info!(
                secs,
                "the previous Roomler process is gone; the mesh starts"
            );
        } else {
            info!(secs, "the previous Roomler process is gone at last");
        }
    }
}

impl Holder {
    /// These are the ones that are not gone yet. Nobody: the gate opens.
    pub fn still_there(&self, pids: Vec<u32>) {
        self.0.send_replace(pids);
    }
}

#[cfg(windows)]
pub use os::born;

#[cfg(windows)]
mod os {
    use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{
        FILETIME, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, WaitForMultipleObjects, WaitForSingleObject,
    };

    use super::{Gate, Holder, Leaving, info, warn};

    /// When the process behind `process` was born ([`Leaving::born`]).
    pub fn born(process: BorrowedHandle<'_>) -> Option<u64> {
        const ZERO: FILETIME = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut born, mut ended, mut kernel, mut user) = (ZERO, ZERO, ZERO, ZERO);
        let process = process.as_raw_handle();
        // SAFETY: a live handle, as its type says; four valid out-params. One that is no
        // process's, or may not ask, fails the call.
        let ok =
            unsafe { GetProcessTimes(process, &mut born, &mut ended, &mut kernel, &mut user) } != 0;
        ok.then(|| (u64::from(born.dwHighDateTime) << 32) | u64::from(born.dwLowDateTime))
    }

    /// `leaving`'s process, to be waited for, or why there is nothing to wait for.
    fn open(leaving: Leaving) -> Result<OwnedHandle, String> {
        let rights = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: a plain open.
        let handle = unsafe { OpenProcess(rights, 0, leaving.pid) };
        if handle.is_null() {
            // SAFETY: the calling thread's own last error.
            let error = unsafe { GetLastError() };
            return Err(format!("it cannot be opened (error {error})"));
        }
        // SAFETY: a handle this function opened, owned from here on.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        if born(process.as_handle()) != Some(leaving.born) {
            return Err("that process id is another program's now".into());
        }
        // SAFETY: a live handle opened with SYNCHRONIZE; a wait of 0 ms only asks.
        if unsafe { WaitForSingleObject(handle, 0) } != WAIT_TIMEOUT {
            return Err("it is gone".into());
        }
        Ok(process)
    }

    /// Shut while one of `leaving` is there, open at once where none is.
    pub(super) fn gate_for(leaving: &[Leaving]) -> Gate {
        let mut there = Vec::new();
        for one in leaving {
            match open(*one) {
                Ok(process) => there.push((one.pid, process)),
                Err(why) => info!(
                    pid = one.pid,
                    %why,
                    "the mesh does not wait for the previous Roomler process"
                ),
            }
        }
        if there.is_empty() {
            return Gate::open();
        }
        let (holder, gate) = Gate::held(pids(&there));
        let wait = move || see_out(there, &holder);
        let name = "previous-daemon".to_string();
        if let Err(e) = std::thread::Builder::new().name(name).spawn(wait) {
            // The closure is gone, and the holder in it: the gate is open.
            warn!(%e, "no thread to wait for the previous Roomler process; the mesh starts at once");
        }
        gate
    }

    fn pids(there: &[(u32, OwnedHandle)]) -> Vec<u32> {
        there.iter().map(|(pid, _)| *pid).collect()
    }

    /// Until every one of `there` is gone.
    ///
    /// ⚠️ Not a line in the log before the gate is open: a log that takes no line must not
    /// keep the mesh away.
    fn see_out(mut there: Vec<(u32, OwnedHandle)>, holder: &Holder) {
        while !there.is_empty() {
            let handles: Vec<HANDLE> = there.iter().map(|(_, p)| p.as_raw_handle()).collect();
            let count = handles.len() as u32;
            // SAFETY: `count` live handles opened with SYNCHRONIZE, which `there` owns
            // until after the call.
            let gone = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, INFINITE) };
            match gone.checked_sub(WAIT_OBJECT_0) {
                Some(at) if at < count => drop(there.remove(at as usize)),
                _ => {
                    // SAFETY: the calling thread's own last error.
                    let error = unsafe { GetLastError() };
                    holder.still_there(Vec::new());
                    warn!(
                        error,
                        "the previous Roomler process cannot be waited for; the mesh starts"
                    );
                    return;
                }
            }
            holder.still_there(pids(&there));
        }
    }
}

#[cfg(not(windows))]
mod os {
    use super::{Gate, Leaving, warn};

    /// Nothing here says the word, and a process that ended is gone.
    pub(super) fn gate_for(leaving: &[Leaving]) -> Gate {
        warn!(
            ?leaving,
            "a word about the daemon before this one means nothing on this system"
        );
        Gate::open()
    }
}

#[cfg(test)]
mod tests;
