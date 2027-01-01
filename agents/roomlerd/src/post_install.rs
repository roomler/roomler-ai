// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Post-install watcher subprocess.
//!
//! Spawned by the updater immediately before the agent exits to make
//! room for the installer. Tracks the installer process by PID,
//! captures its exit code, then verifies that the new binary on
//! disk reports the expected version. Writes a typed outcome JSON
//! to `<log_dir>/last-install.json` so an operator (or the next
//! startup of the agent) can read what actually happened.
//!
//! ## Why a separate process
//!
//! The agent's own EXE is about to be overwritten by msiexec /
//! dpkg / installer(8). We can't sit in the same process and wait
//! for that to finish, because:
//!   1. Windows MSI on a running EXE either fails outright with
//!      `ERROR_SHARING_VIOLATION` or schedules the rename for next
//!      reboot — neither of which is the intent.
//!   2. The exit-and-let-the-supervisor-relaunch flow that the
//!      Scheduled Task / systemd / launchd model relies on means
//!      the parent agent process IS exiting; there's no one home
//!      to call back into when the installer finishes.
//!
//! The watcher's binary image is mapped before the installer ran;
//! the file at the same path on disk is then overwritten by the
//! installer, but the watcher's mapped pages stay valid for the
//! lifetime of the process. When the watcher exits, the new
//! binary's pages are what subsequent invocations load.
//!
//! ## Why the watcher runs from a staged COPY on Windows
//!
//! (#5122: an update FROM a release that has it uses no Restart Manager
//! and ends nobody but the service. What follows is about the updates
//! from older ones, whose own package decides, and the copy also keeps
//! the watcher from holding a file the installer replaces.)
//!
//! Mapped pages survive the overwrite, but Windows Installer's
//! RestartManager doesn't care about pages — it enumerates the
//! *processes holding the files being replaced* and shuts down the
//! ones whose SID it can manage. A watcher spawned from
//! `<install>\roomlerd.exe` IS such a process, so RM killed it
//! seconds into every install that had contended files (field
//! forensic 2026-08-21 on the dev host: `last-install.json` frozen
//! at `InProgress`, watcher born 02:54:11, RM app-shutdown
//! 02:54:12) — the wedge-recovery and service-start safety nets
//! below never ran on exactly the installs that needed them. The
//! updater therefore copies the EXE into the update staging dir and
//! spawns the watcher from the copy (`updater::stage_watcher_exe`),
//! passing `--origin-exe <install-dir exe>` so flavour
//! classification and the version probe still target the real
//! install rather than the copy's %TEMP% location (which would
//! misclassify as PerUser — same trap as the install wizard,
//! see `spawn_installer_inner`'s doc).
//!
//! #4302 — the copy alone was not enough. Read on a per-Machine
//! hop, the staged copy still held files that the update replaces,
//! and the installer's Restart Manager session ended it with a
//! console control event 1.9 s after it started, before its
//! verdict. So the updater stages the copy so that everything it
//! loads sits beside it, and gives it a console of its own
//! (`updater::stage_watcher_exe`, `updater::watcher_creation_flags`).
//! The record names any file of the install folder the watcher
//! holds when it begins ([`InstallWatcher`]), and a console control
//! event that stops the watcher is noted in the record before the
//! stop goes on (`console_event_answer`).
//!
//! ## Lifecycle
//!
//! 1. Updater downloads installer. Windows: it then makes the staged
//!    COPY of the EXE for step 3, before anything of the install
//!    begins: an update begins with its copy, or not at all
//!    (`updater::spawn_update_with_watch`).
//! 2. Updater spawns msiexec / dpkg / installer(8) as a child.
//! 3. Updater spawns `roomlerd post-install-watch
//!    --installer-pid <pid> --installer-path <path>
//!    --expected-version <tag>` — on Windows from the staged COPY
//!    with `--origin-exe <install-dir exe>` appended (see
//!    "Why the watcher runs from a staged COPY" above), and which
//!    process the updater is ([`starter`]).
//! 4. Updater exits the parent agent so the OS releases its EXE
//!    file lock.
//! 5. Watcher polls the installer PID until it exits or 10 min
//!    elapses. On Windows it waits longer while the service runs, and
//!    then ends what hangs of this install, and only that, and runs the
//!    staged installer once more ([`stuck_install`], #5379). With
//!    `ROOMLERD_WATCHER_ONLY_OURS=0` it does what it did before: ends
//!    every msiexec after 10 min and re-runs the installer ONCE
//!    ([`recover_wedged_install`]).
//! 6. Watcher waits 2 s for the FS to settle, runs `<own-path>
//!    --version`, compares against the expected tag. Windows: when
//!    the own-path probe can't verify (P4b renamed the install
//!    folder, so a rename-hop watcher runs from the vacated dir),
//!    it falls back to probing `…\Roomler\roomlerd.exe` for the
//!    running flavour.
//! 7. Watcher writes `last-install.json` and exits. Windows
//!    perMachine: as a last act the watcher SETTLES the SCM service
//!    ([`settle_service`], #2711) — waits out a stop or start still in
//!    flight, starts it whenever it reads STOPPED, and believes RUNNING only
//!    once it has held for [`SERVICE_STABLE_FOR`]. Every observed wedge left
//!    the service STOPPED (the MSI never reached StartServices), Restart
//!    Manager can stop the NEW service after the install has finished, and a
//!    host that stays down is worse than any install verdict. Elsewhere the
//!    agent comes back within a minute of the install (the per-user Scheduled
//!    Task, whose registration by the new MSI adds the one-shot starts: #3292,
//!    `service::windows::start_soon_triggers`), within 5 s (systemd,
//!    `Restart=always`), or through the `.pkg`'s postinstall (launchd skips a
//!    clean exit); the new binary reads `last-install.json` at startup.
//! 8. A watcher can be stopped before step 7, and a release cannot reach the
//!    watcher of the release before it. So the next daemon, once healthy, settles
//!    a record still at `InProgress` ([`settle_unreported`], #3302).
//!
//! ## What this is NOT
//!
//! - It does NOT roll back failed installs. That's Phase 6.3's job
//!   (last-known-good rollback) — this watcher just records what
//!   happened.
//! - It does NOT verify install signatures. The MSI's Authenticode
//!   chain is checked by the OS at install time; we trust that.

use anyhow::{Context, Result};
#[cfg(target_os = "windows")]
use roomler_node_core::no_wait::{self, Deadline};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tunnel_core::localapi::{InstallDaemon, LastInstallStatus};

/// #5098 — the per-Machine service an update left unregistered, registered
/// again.
#[cfg(any(target_os = "windows", test))]
pub(crate) mod missing_service;

/// #5098 — the SystemContext mode a failed per-Machine update turned off, turned
/// on again.
#[cfg(any(target_os = "windows", test))]
mod rolled_back_mode;

/// #5098 — a worker that starts soon after a failed update leaves its first
/// check to the timer.
mod failed_lately;
pub use failed_lately::an_install_may_stop_us;
#[cfg(target_os = "windows")]
pub(crate) use failed_lately::last_update;
#[cfg(test)]
pub(crate) use failed_lately::{AtWorkHere, OurInstall};
pub(crate) use failed_lately::{first_check_held, our_install};

/// #5362 — the process that started this watcher, which a per-user relaunch waits
/// for.
pub mod starter;

/// #5379, #5196 — an update that does not come to its end: only what belongs to it
/// is ended, and no end leaves the device without its service.
#[cfg(any(target_os = "windows", test))]
mod stuck_install;

/// #3808 — the record of an install root makes on a Mac.
pub(crate) mod mac_record;
use mac_record::{RECORD_FILE, machine_record};

/// Wall-clock budget for waiting on the installer to finish.
/// Conservative — the longest-observed install in the field is
/// ~3 min on a Windows host with active EDR scanning the MSI.
pub const INSTALLER_BUDGET: Duration = Duration::from_secs(600);

/// Pause after installer exit before running the new binary's
/// `--version`. Lets the FS settle (cargo-wix MSI sometimes
/// fsyncs after process exit).
pub const POST_INSTALL_SETTLE: Duration = Duration::from_secs(2);

/// #3302 — how long a record can sit at `InProgress` with a watcher still at work
/// on it: [`INSTALLER_BUDGET`], and on Windows all that [`stuck_install`] can take,
/// with the service settle. Past this nothing is going to write a verdict.
pub const WATCHER_LIFETIME: Duration = Duration::from_secs(LastInstallStatus::STALE_AFTER_SECS);

/// How long an update asks for files that another program has open: the updater for
/// all that it replaces, and the watcher before each start of the installed binary
/// (`roomler_node_core::no_wait`). Past it the step is not made, and that is what the
/// log and the record say.
#[cfg(target_os = "windows")]
pub(crate) const HELD_WAIT: Duration = Duration::from_secs(5);

/// After each of the two `taskkill` runs that end a wedged installer.
#[cfg(target_os = "windows")]
const RECOVERY_PAUSE: Duration = Duration::from_secs(5);

/// How long the installed binary gets for its `--version`: what comes after it is
/// the look at the service, and that has to come.
#[cfg(target_os = "windows")]
const VERSION_BUDGET: Duration = Duration::from_secs(60);

/// Persistent record of the most recent install attempt. Written
/// to `<log_dir>/last-install.json`. The new agent reads this at
/// startup to surface success / failure to the operator.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallOutcome {
    pub installer_pid: u32,
    pub installer_path: String,
    pub expected_version: String,
    pub started_unix: u64,
    pub finished_unix: Option<u64>,
    pub installer_exit_code: Option<i32>,
    pub new_binary_path: Option<String>,
    pub new_binary_version: Option<String>,
    pub status: InstallStatus,
    pub note: String,
    /// FR-150 P1b — a Windows per-user daemon after the verdict, and how the
    /// watcher brought it back ([`relaunch_user_daemon`]). Absent from a
    /// record of an older watcher, which still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon: Option<InstallDaemon>,
    /// #4302 — the watcher that wrote this record, as it found itself when it
    /// began. Absent from a record of an older watcher, which still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watcher: Option<InstallWatcher>,
    /// #5098 — the per-Machine service was missing after the install, and what
    /// the watcher did about it. Absent when it was there, and from a record of
    /// an older watcher, which still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_service: Option<MissingService>,
}

/// #5098 — a per-Machine install that left no `Roomler` service, as the watcher
/// found it ([`missing_service`]). Names of `Environment` entries, never a value.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub struct MissingService {
    /// The service is registered again: by this watcher, or by somebody else
    /// meanwhile, which `steps` says.
    pub registered: bool,
    /// What the watcher did, and each answer, in order; or why it left it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
}

/// #4302 — the watcher process behind a record. Written with the `InProgress`
/// state, before the wait, so a record whose watcher never came back still says
/// which process it was and what it held.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub struct InstallWatcher {
    pub pid: u32,
    /// The files in the install folder that the watcher held open when it began,
    /// read from its own module list: file names, lower case, sorted, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub enum InstallStatus {
    /// Watcher is still waiting on the installer to exit. Persisted
    /// at watch-start so a watcher that itself crashes leaves a
    /// trail of "we got this far."
    InProgress,
    /// The new binary answers the expected version. The installer went through
    /// ([`installer_went_through`]), or nobody read how it ended (#3302: gone before
    /// the watcher looked, or the watcher stopped first and the next daemon IS that
    /// version).
    SucceededVerified,
    /// Installer went through ([`installer_went_through`]) but the version check
    /// failed (binary missing, wrong version, or `--version` didn't run). The
    /// install probably worked; surface this so an operator can
    /// investigate without us assuming the worst.
    SucceededUnverified,
    /// Installer exited with a code that is no success, or it was gone before its
    /// exit could be read and the expected version is not on disk (#3302). The
    /// agent's old binary is still in place and the supervisor will keep
    /// running it on next logon.
    InstallerFailed,
    /// Installer didn't exit within `INSTALLER_BUDGET`. We give up
    /// rather than block the watcher process forever.
    Timeout,
    /// #3302 — nothing wrote a verdict in [`WATCHER_LIFETIME`], and the daemon that
    /// found the record is not the version it was for. Written by that daemon, never
    /// by a watcher.
    WatcherStopped,
}

/// Resolve the path this process writes its install record to: its own log
/// dir, and as root on a Mac the machine's record ([`machine_record`]).
/// Returns `None` only when [`crate::logging::log_dir`] does (i.e.
/// the platform doesn't expose a data dir or `logging::init()`
/// hasn't run).
pub fn outcome_path() -> Option<PathBuf> {
    mac_record::record_to_write(crate::logging::log_dir(), mac_record::roots_to_write())
}

/// Persist the outcome to `<log_dir>/last-install.json`, whole: see
/// [`write_outcome_at`].
pub fn write_outcome(outcome: &InstallOutcome) -> Result<PathBuf> {
    let path = outcome_path().context("no log dir resolvable")?;
    write_outcome_at(&path, outcome)?;
    Ok(path)
}

/// #4302 — one lock over every write of the record in this process. The
/// watcher's console control handler ([`note_console_event_at`]) reads, adds to
/// and writes the record on a thread of its own, beside the main thread's writes.
/// A writer that panicked leaves the record as whole as the rename made it, so a
/// poisoned lock is taken anyway. A daemon's settle runs in another process and
/// stays outside it: a watcher that comes back after a settle writes over it
/// with what it knows (#3302).
static RECORD_LOCK: Mutex<()> = Mutex::new(());

/// #4302 — a count of this process's record writes, which names each one's
/// fresh file ([`fresh_record_path`]).
static RECORD_WRITES: AtomicU64 = AtomicU64::new(0);

/// [`RECORD_LOCK`], taken whatever a panicked writer left.
fn record_lock() -> MutexGuard<'static, ()> {
    RECORD_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// #4302 — `lock` within `wait`, or `None`. For a caller that must never be held
/// up for long, such as the watcher's console control handler.
#[cfg(any(target_os = "windows", test))]
fn lock_within<T>(lock: &Mutex<T>, wait: Duration) -> Option<MutexGuard<'_, T>> {
    use std::sync::TryLockError;
    let deadline = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(held) => return Some(held),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// [`write_outcome`] into a given file: the settle writes a record back where it
/// found it.
fn write_outcome_at(path: &Path, outcome: &InstallOutcome) -> Result<()> {
    let _held = record_lock();
    write_record_file(path, outcome)
}

/// #4302 — the pauses before each try of a record's rename. A file just written
/// can be held for a moment by a scanner, which refuses the rename.
pub(crate) const RECORD_RENAME_PAUSES: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(10),
    Duration::from_millis(40),
];

/// #4302 — the write itself, under [`RECORD_LOCK`]: the record goes into a fresh
/// file in the same folder, which is then renamed over the record. A reader
/// finds the last record or the new one, never part of one. If every rename is
/// refused (another process holds the record open without sharing its
/// deletion), the record is written in place, as before.
fn write_record_file(path: &Path, outcome: &InstallOutcome) -> Result<()> {
    let json = serde_json::to_string_pretty(outcome).context("serialising install outcome")?;
    // #3808 — the machine's record is for every account to read, whatever this
    // process's umask is: `sudo` keeps the person's.
    #[cfg(unix)]
    if let (Some(folder), true) = (path.parent(), machine_record().as_deref() == Some(path)) {
        return crate::held_release::write_for_every_account(folder, RECORD_FILE, json.as_bytes())
            .with_context(|| format!("writing {}", path.display()));
    }
    // FR-145 P2 — in a process that holds its `service-logs`, by handle: a
    // fresh file below the held folder, renamed onto the record, with the same
    // pauses. Never written in place: by handle nothing writes into whatever
    // stands at the name.
    #[cfg(windows)]
    if let Some((held, name)) = crate::logging::held_logs::held_file(path) {
        let mut written = Ok(());
        for pause in RECORD_RENAME_PAUSES {
            std::thread::sleep(pause);
            written = held.write_file(name, json.as_bytes());
            if written.is_ok() {
                break;
            }
        }
        return written.with_context(|| format!("writing {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let fresh = fresh_record_path(path);
    if let Err(e) = std::fs::write(&fresh, &json) {
        let _ = std::fs::remove_file(&fresh);
        return Err(e).with_context(|| format!("writing {}", fresh.display()));
    }
    let mut refused = None;
    for pause in RECORD_RENAME_PAUSES {
        std::thread::sleep(pause);
        match std::fs::rename(&fresh, path) {
            Ok(()) => return Ok(()),
            Err(e) => refused = Some(e),
        }
    }
    let _ = std::fs::remove_file(&fresh);
    tracing::debug!(
        error = ?refused,
        path = %path.display(),
        "the record's rename was refused; writing it in place"
    );
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

/// #4302 — the fresh file of one write: beside the record, named for this process
/// and this write, so no two writers ever share one.
fn fresh_record_path(path: &Path) -> PathBuf {
    let write = RECORD_WRITES.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map_or_else(|| RECORD_FILE.into(), |n| n.to_string_lossy());
    path.with_file_name(format!("{name}.{}-{write}.tmp", std::process::id()))
}

/// #3302 — every file a record may be in, this process's own log dir first.
///
/// ⚠️ A SystemContext worker logs to `service-logs`, and the watcher it spawns has no
/// service role, so the watcher writes its record into SYSTEM's profile. Reading only
/// its own dir, the worker's settle never found a record: read on a per-machine
/// guest, the record stayed `InProgress` past the clean-run threshold. The watcher is
/// always the outgoing release's code, so the reader is the side that can be fixed.
///
/// #3808 — and on a Mac the machine's record ([`machine_record`]), which either half
/// may read. Root never looks in a person's folder.
fn outcome_paths() -> Vec<PathBuf> {
    // A unit test has no record of its own here, and the one that is there is an
    // installed daemon's.
    if cfg!(test) {
        return Vec::new();
    }
    let own = record_paths_in(crate::logging::log_dir(), crate::logging::profile_log_dir());
    mac_record::beside(own, machine_record())
}

/// [`outcome_paths`] from its two directories: each once, own first.
fn record_paths_in(own: Option<PathBuf>, profile: Option<PathBuf>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in [own, profile].into_iter().flatten() {
        let path = dir.join("last-install.json");
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// The record file most recently written among `paths`, if any exists.
fn newest_record_path(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut newest: Option<(&PathBuf, std::time::SystemTime)> = None;
    for path in paths {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let written = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.is_none_or(|(_, seen)| written > seen) {
            newest = Some((path, written));
        }
    }
    newest.map(|(path, _)| path.clone())
}

/// The record in one file.
fn read_outcome_at(path: &Path) -> Result<InstallOutcome> {
    let raw =
        crate::logging::read_text(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
}

/// Whether `e` says that another program has a record open. That is not "no
/// record" and not "one that does not read": whoever asks has its own answer.
fn is_in_use(e: &anyhow::Error) -> bool {
    #[cfg(windows)]
    return roomler_node_core::no_wait::comes_from_held(e);
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

/// The record most recently written among `paths`, with its file. The newest file
/// speaks even when it doesn't parse, so an unreadable record is never hidden by an
/// older one that reads.
fn read_newest_outcome(paths: &[PathBuf]) -> Result<Option<(PathBuf, InstallOutcome)>> {
    let Some(path) = newest_record_path(paths) else {
        return Ok(None);
    };
    let outcome = read_outcome_at(&path)?;
    Ok(Some((path, outcome)))
}

/// Read the most recent install outcome, if any. Returns `None`
/// when the file doesn't exist (first install, or successful
/// install where the operator manually deleted it). Errors are
/// surfaced — a corrupt file is operator-actionable.
pub fn read_outcome() -> Result<Option<InstallOutcome>> {
    Ok(read_newest_outcome(&outcome_paths())?.map(|(_, outcome)| outcome))
}

/// Run the watcher loop. Blocks until the installer exits or the
/// budget elapses, then writes the outcome JSON. Returns Ok(()) on
/// every observed outcome — the JSON's `status` field carries the
/// real verdict.
///
/// `origin_exe`: the daemon EXE inside the real install dir, passed
/// when the watcher runs from a staged copy (see the module docs).
/// `None` = the watcher runs from the install dir itself, so its own
/// `current_exe` is the correct probe/flavour source.
/// Whether the watcher must wait on `installer_pid` at all.
///
/// ⚠️ Waiting is never correct for an install that already completed in the
/// daemon's own process. On Linux BOTH install paths are synchronous — the
/// tarball path does the work inline and hands back `std::process::id()`
/// (`updater.rs`, `install_tarball_linux`), and the `.deb` path `wait()`s on its
/// child and hands back an already-reaped pid. So the pid handed over is either
/// the DAEMON's or a corpse, and polling it means the watcher's only exit
/// condition is **its own parent's death** — which is also precisely what kills
/// it, because the daemon's exit tears down the systemd unit's cgroup.
///
/// That is why `last-install.json` sat at `InProgress` on every Linux host: one
/// still showed `agent-v0.4.16` written 2026-08-29 while the host was running
/// 0.4.50. See FR-67 (#1267).
///
/// ⚠️ Windows keeps the wait: msiexec is genuinely asynchronous and
/// `recover_wedged_install` depends on observing its exit.
fn should_wait_for_installer(installer_pid: u32, already_exited: bool) -> bool {
    if already_exited {
        return false;
    }
    // A zero pid is not waitable; `kill(0, 0)` addresses the caller's whole
    // process group, which would make the poll succeed forever.
    installer_pid != 0
}

pub fn watch(
    installer_pid: u32,
    installer_path: PathBuf,
    expected_version: String,
    origin_exe: Option<PathBuf>,
    already_exited: bool,
    starter: Option<starter::Starter>,
) -> Result<InstallOutcome> {
    // #5362 — first of all, while it most likely still runs: from here on its number
    // is nobody else's.
    #[cfg(target_os = "windows")]
    let starter = starter
        .filter(|_| {
            install_flavour(origin_exe.as_deref()) == crate::updater::WindowsInstallFlavour::PerUser
        })
        .and_then(starter::Starter::open);
    #[cfg(not(target_os = "windows"))]
    let _ = starter;
    let started_unix = unix_now();
    let mut outcome = InstallOutcome {
        installer_pid,
        installer_path: installer_path.display().to_string(),
        expected_version: expected_version.clone(),
        started_unix,
        finished_unix: None,
        installer_exit_code: None,
        new_binary_path: None,
        new_binary_version: None,
        status: InstallStatus::InProgress,
        note: String::new(),
        daemon: None,
        watcher: None,
        missing_service: None,
    };
    // #4302 — which process this is, and which files of the install folder it
    // holds: an update that replaces one of them may end the watcher before its
    // verdict, and then this record is what is left to say so.
    #[cfg(target_os = "windows")]
    {
        let me = watcher_self(origin_exe.as_deref());
        if me.held.is_empty() {
            tracing::info!(
                pid = me.pid,
                "the post-install watcher holds no file in the install folder"
            );
        } else {
            tracing::warn!(
                pid = me.pid,
                held = %me.held.join(", "),
                "the post-install watcher holds files in the install folder; an update that \
                 replaces them may end it before its verdict"
            );
        }
        outcome.watcher = Some(me);
    }
    // Persist the InProgress state immediately so a watcher that
    // crashes mid-wait still leaves a forensic trail.
    let first = write_outcome(&outcome);
    // #4302 — and a watcher that a console control event stops says so in it.
    #[cfg(target_os = "windows")]
    if let Ok(path) = first {
        note_console_stops_in(path);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = first;

    // #5379 — `None`: switched off, and then everything is as it was before.
    #[cfg(target_os = "windows")]
    let mut ours = stuck_install::Ours::of_this_update(
        installer_pid,
        &installer_path,
        &expected_version,
        origin_exe.as_deref(),
    );
    let exit = if should_wait_for_installer(installer_pid, already_exited) {
        #[cfg(target_os = "windows")]
        match ours.as_mut() {
            Some(ours) => ours.wait(&mut outcome),
            None => wait_for_pid(installer_pid, INSTALLER_BUDGET),
        }
        #[cfg(not(target_os = "windows"))]
        wait_for_pid(installer_pid, INSTALLER_BUDGET)
    } else {
        // Nothing to observe: the install finished before this process
        // existed. Treat it as a clean exit and go straight to verifying the
        // binary that is now on disk.
        tracing::info!(
            installer_pid,
            "installer already completed synchronously — verifying without waiting"
        );
        WaitOutcome::Exited(0)
    };
    // #5125 — the install and its one retry each used up their time.
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut wedged_twice = false;
    match exit {
        WaitOutcome::Exited(code) => {
            outcome.installer_exit_code = Some(code);
            if installer_went_through(code) {
                verify_new_binary(
                    &mut outcome,
                    &expected_version,
                    origin_exe.as_deref(),
                    already_exited,
                );
                note_reboot_asked(&mut outcome, code);
            } else {
                outcome.status = InstallStatus::InstallerFailed;
                outcome.note = format!("installer exited with {code}");
                tracing::error!(exit = code, "installer failed");
                #[cfg(target_os = "windows")]
                if code == crate::held_files::ANOTHER_INSTALL_RUNS {
                    crate::held_files::never_began();
                }
            }
        }
        WaitOutcome::AlreadyGone => {
            verify_new_binary(
                &mut outcome,
                &expected_version,
                origin_exe.as_deref(),
                already_exited,
            );
            verdict_with_no_exit_code(&mut outcome);
            tracing::warn!(status = ?outcome.status, "installer was gone before its exit could be read");
        }
        WaitOutcome::Timeout => {
            // Windows: this is the field-reproduced msiexec wedge
            // (client alive forever, service left stopped). End what
            // hangs of it and run the staged installer once more — see
            // the module docs, step 5.
            #[cfg(target_os = "windows")]
            {
                let origin = origin_exe.as_deref();
                wedged_twice = match ours.as_mut() {
                    Some(ours) => {
                        ours.recover(&installer_path, &expected_version, origin, &mut outcome)
                    }
                    None => recover_wedged_install(
                        installer_pid,
                        &installer_path,
                        &expected_version,
                        origin,
                        &mut outcome,
                    ),
                };
            }
            #[cfg(not(target_os = "windows"))]
            {
                outcome.status = InstallStatus::Timeout;
                outcome.note = format!(
                    "installer did not exit within {}s",
                    INSTALLER_BUDGET.as_secs()
                );
                tracing::error!("installer timed out");
            }
        }
        WaitOutcome::Error(e) => {
            outcome.status = InstallStatus::Timeout;
            outcome.note = format!("waiting for installer pid: {e}");
            tracing::error!(error = %e, "installer wait failed");
        }
    }
    outcome.finished_unix = Some(unix_now());
    // #5125 — before the service is seen to below: the daemon that starts there reads
    // whether this release is one to leave alone.
    {
        #[cfg(target_os = "windows")]
        let per_machine = install_flavour(origin_exe.as_deref())
            == crate::updater::WindowsInstallFlavour::PerMachine;
        #[cfg(not(target_os = "windows"))]
        let per_machine = true;
        let store = crate::held_release::Store::of(per_machine);
        tell_the_held_release(&store, &outcome, wedged_twice);
    }
    // Last act on Windows perMachine: whatever the verdict, never
    // leave the host's SCM service stopped. The settle can take up to
    // SERVICE_SETTLE_BUDGET, so the install's own verdict is on disk
    // first: a watcher that dies mid-settle still leaves it behind.
    // perUser (FR-150 P1b): the daemon runs, or the record says why not.
    #[cfg(target_os = "windows")]
    {
        let flavour = install_flavour(origin_exe.as_deref());
        // #5098 — first of all: what the record of the last SystemContext switch
        // says now is the rollback's word, and a person's a moment later.
        let failed = rolled_back_mode::rolled_back_install(
            flavour == crate::updater::WindowsInstallFlavour::PerMachine,
            &outcome,
            missing_service::handed_over(),
            missing_service::last_switch,
        );
        let _ = write_outcome(&outcome);
        ensure_service_running(
            &mut outcome,
            flavour,
            origin_exe.as_deref(),
            failed.as_ref(),
            starter,
        );
    }
    let _ = write_outcome(&outcome);
    Ok(outcome)
}

/// #5125 — a verdict in the record of the release this device leaves alone: an MSI
/// that failed counts as [`crate::held_release::msi_try_counts`] says, and one that
/// went through is over, a held file (3010) or not. Off Windows a watcher reads no
/// exit code, and the new binary's own version is what says it went through.
fn tell_the_held_release(
    store: &crate::held_release::Store,
    outcome: &InstallOutcome,
    wedged_twice: bool,
) {
    let code = outcome.installer_exit_code;
    let went_through = if cfg!(target_os = "windows") {
        code.is_some_and(installer_went_through)
    } else {
        outcome.status == InstallStatus::SucceededVerified
    };
    crate::held_release::watched_install_ended(
        store,
        &outcome.expected_version,
        outcome.started_unix,
        crate::held_release::msi_try_counts(code, wedged_twice),
        went_through,
        &outcome.note,
    );
}

/// #5122 — what the updater found at a later check, added to the last install's
/// record where that is about `release`: a `roomlerd.exe` still held, say. Once for
/// the same words, and never while a watcher can be at work on the record. The
/// status stays the watcher's, so the devices page says what it said.
pub(crate) fn note_on_last_install(release: &str, words: &str) {
    note_on_last_install_in(&outcome_paths(), release, words);
}

/// [`note_on_last_install`] over given record files. Whether it was written.
fn note_on_last_install_in(paths: &[PathBuf], release: &str, words: &str) -> bool {
    let Ok(Some((path, mut outcome))) = read_newest_outcome(paths) else {
        return false;
    };
    let about = crate::updater::parse_version(&outcome.expected_version);
    if about.is_none()
        || about != crate::updater::parse_version(release)
        || outcome.status == InstallStatus::InProgress
        || outcome.note.contains(words)
    {
        return false;
    }
    outcome.note = with_note(&outcome.note, words);
    match write_outcome_at(&path, &outcome) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "could not add to the last install's record");
            false
        }
    }
}

/// #4302 — the console control events Windows hands a handler (`wincon.h`).
#[cfg(any(target_os = "windows", test))]
const CTRL_C_EVENT: u32 = 0;
#[cfg(any(target_os = "windows", test))]
const CTRL_BREAK_EVENT: u32 = 1;
#[cfg(any(target_os = "windows", test))]
const CTRL_CLOSE_EVENT: u32 = 2;
#[cfg(test)]
const CTRL_LOGOFF_EVENT: u32 = 5;
#[cfg(test)]
const CTRL_SHUTDOWN_EVENT: u32 = 6;

/// #4302 — what a watcher stopped by a console control event leaves in its
/// record, before its verdict and after it.
#[cfg(any(target_os = "windows", test))]
const STOPPED_BEFORE_VERDICT: &str =
    "the watcher was stopped by a console control event before its verdict";
#[cfg(any(target_os = "windows", test))]
const STOPPED_AFTER_VERDICT: &str =
    "the watcher was stopped by a console control event after its verdict";

/// #4302 — how long the console control handler waits for the record's lock
/// before it lets the stop go on without its note.
#[cfg(any(target_os = "windows", test))]
const CONSOLE_NOTE_WAIT: Duration = Duration::from_millis(200);

/// #4302 — what the watcher's console control handler does with one event: the
/// note it adds to the record, if any, and whether it handled the event. It
/// never handles one, so the next handler, Windows' own, ends the watcher as it
/// did before the handler existed, and Restart Manager can still stop it. Ctrl+C,
/// Ctrl+Break and a closed console are noted. A log-off or a shut-down is the
/// system's own business, and the record says nothing of it.
#[cfg(any(target_os = "windows", test))]
fn console_event_answer(event: u32, has_verdict: bool) -> (Option<&'static str>, bool) {
    let note = match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT if has_verdict => {
            Some(STOPPED_AFTER_VERDICT)
        }
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => Some(STOPPED_BEFORE_VERDICT),
        _ => None,
    };
    (note, false)
}

/// #4302 — the console control handler's work on the record at `path`: add the
/// note [`console_event_answer`] gives for `event`. Waits at most `wait` for the
/// record's lock, then gives up, because a stop must never wait on the record.
/// Whether the note was written.
#[cfg(any(target_os = "windows", test))]
fn note_console_event_at(path: &Path, event: u32, wait: Duration) -> bool {
    let Some(_held) = lock_within(&RECORD_LOCK, wait) else {
        return false;
    };
    let Ok(mut outcome) = read_outcome_at(path) else {
        return false;
    };
    let has_verdict = outcome.status != InstallStatus::InProgress;
    let (Some(note), _) = console_event_answer(event, has_verdict) else {
        return false;
    };
    outcome.note = with_note(&outcome.note, note);
    write_record_file(path, &outcome).is_ok()
}

/// #4302 — the record the watcher's console control handler adds to.
#[cfg(target_os = "windows")]
static CONSOLE_NOTE_RECORD: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// #4302 — from here on, a console control event that reaches the watcher is
/// noted in the record at `path` before the watcher stops. Restart Manager stops
/// a console program that holds a file an install replaces with such an event.
#[cfg(target_os = "windows")]
fn note_console_stops_in(path: PathBuf) {
    if CONSOLE_NOTE_RECORD.set(path).is_err() {
        return;
    }
    // SAFETY: `on_console_event` has the signature Windows calls a handler with,
    // and as a plain function it lives as long as the process.
    let set = unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), 1)
    };
    if set == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "could not set the post-install watcher's console control handler"
        );
    }
}

/// #4302 — Windows runs this on a thread of its own for each console control
/// event that reaches the watcher: [`note_console_event_at`], then FALSE.
#[cfg(target_os = "windows")]
unsafe extern "system" fn on_console_event(event: u32) -> windows_sys::Win32::Foundation::BOOL {
    if let Some(path) = CONSOLE_NOTE_RECORD.get()
        && note_console_event_at(path, event, CONSOLE_NOTE_WAIT)
    {
        tracing::warn!(
            event,
            "a console control event is stopping the post-install watcher; its record says so"
        );
    }
    let (_, handled) = console_event_answer(event, false);
    i32::from(handled)
}

/// `note` with `more` after it, or `more` alone when there is no note yet.
fn with_note(note: &str, more: &str) -> String {
    if note.is_empty() {
        more.to_owned()
    } else {
        format!("{note}; {more}")
    }
}

/// The flavour of the install this watcher is watching. Prefers the
/// `--origin-exe` path (the real install dir) over the watcher's own
/// location — a staged-copy watcher runs from %TEMP%, which the path
/// heuristic would misclassify as PerUser and thereby skip the
/// perMachine service check AND pick the wrong elevation path on the
/// wedge retry.
#[cfg(target_os = "windows")]
fn install_flavour(origin: Option<&std::path::Path>) -> crate::updater::WindowsInstallFlavour {
    match origin {
        Some(p) => crate::updater::classify_install_flavour_from_path(p),
        None => crate::updater::current_install_flavour(),
    }
}

/// #4302 — this watcher as its record names it: its pid, and the files of the
/// install folder it holds. The install folder is `--origin-exe`'s, or, for a
/// watcher started from the install folder itself, its own.
#[cfg(target_os = "windows")]
fn watcher_self(origin: Option<&Path>) -> InstallWatcher {
    let exe = origin
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_exe().ok());
    let held = match exe.as_deref().and_then(Path::parent) {
        Some(dir) => held_in(&own_modules(), dir),
        None => Vec::new(),
    };
    InstallWatcher {
        pid: std::process::id(),
        held,
    }
}

/// #4302 — the files this process has open as modules, as its module list
/// names them, the executable first. Empty when the list cannot be read.
#[cfg(target_os = "windows")]
fn own_modules() -> Vec<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::ProcessStatus::{
        K32EnumProcessModules, K32GetModuleFileNameExW,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: the pseudo-handle of this process; it needs no closing.
    let me = unsafe { GetCurrentProcess() };
    let size_of = std::mem::size_of::<HMODULE>();
    let mut mods: Vec<HMODULE> = vec![std::ptr::null_mut(); 256];
    loop {
        let mut needed = 0u32;
        // SAFETY: `mods` holds the byte count passed; `needed` is a valid
        // out-pointer.
        let ok = unsafe {
            K32EnumProcessModules(
                me,
                mods.as_mut_ptr(),
                (mods.len() * size_of) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        let count = needed as usize / size_of;
        if count <= mods.len() {
            mods.truncate(count);
            break;
        }
        // A module was loaded between the two calls: read the list again.
        mods.resize(count, std::ptr::null_mut());
    }
    let mut buf = vec![0u16; 32_768];
    mods.iter()
        .filter_map(|&module| {
            // SAFETY: `module` is a module of this process; `buf` is sized as
            // passed.
            let n =
                unsafe { K32GetModuleFileNameExW(me, module, buf.as_mut_ptr(), buf.len() as u32) };
            (n > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..n as usize])))
        })
        .collect()
}

/// #4302 — the file names among `modules` that sit directly in `dir`, compared
/// the way Windows compares paths: lower case, sorted, each once.
#[cfg(target_os = "windows")]
fn held_in(modules: &[PathBuf], dir: &Path) -> Vec<String> {
    use crate::win_service::companion_procs::normalize;
    let dir = normalize(dir);
    let dir = dir.trim_end_matches('\\');
    let mut held: Vec<String> = modules
        .iter()
        .filter(|m| {
            m.parent()
                .is_some_and(|p| normalize(p).trim_end_matches('\\') == dir)
        })
        .filter_map(|m| m.file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .collect();
    held.sort();
    held.dedup();
    held
}

// RETIRED-NAME-ANCHOR(4): names the folder hosts installed BEFORE P4b; the
// migration reads it, so the old name is the input, not a leftover.
/// Installer exited 0 — give the FS a moment to settle, then run the
/// new binary's `--version`. Through rc.194 the watcher's own
/// current_exe path was ALSO the path the installer wrote to (msiexec
/// replaced the file in place while we were running; our memory map
/// stayed valid). P4b renamed the install folder (`roomler-agent` →
/// `Roomler`), so on the rename hop the watcher — spawned from the OLD
/// directory — only ever sees the stale pending-delete binary at its
/// own path; when that probe can't verify the expected version, fall
/// back to the flavour-derived RENAMED directory.
///
/// With `origin` set (staged-copy watcher) the probe targets the real
/// install path directly — the watcher's own path is a %TEMP% copy of
/// the OLD binary and would always report the pre-update version.
/// How long to let the filesystem settle before probing the new binary.
///
/// The pause exists for ONE reason, stated at [`POST_INSTALL_SETTLE`]: a
/// cargo-wix MSI sometimes fsyncs after the installer process exits. That is a
/// Windows concern about an installer we watched exit.
///
/// ⚠️ When the install completed synchronously it finished BEFORE this watcher
/// existed — there is nothing left to settle, and the wait is pure exposure.
/// Field-measured 2026-09-06 on three hosts: with the wait skipped (P1) the
/// watcher still died inside this 2 s sleep, killed by the cgroup teardown that
/// follows the daemon's exit, leaving `last-install.json` at `InProgress` even
/// though it had started and logged. Removing a sleep we never needed is the
/// cheap half of closing that race — far cheaper than moving the watcher into a
/// transient unit (FR-67 P6), which pays exit-path risk for the same outcome.
fn settle_before_probe(already_exited: bool) -> Duration {
    if already_exited {
        Duration::ZERO
    } else {
        POST_INSTALL_SETTLE
    }
}

fn verify_new_binary(
    outcome: &mut InstallOutcome,
    expected_version: &str,
    origin: Option<&std::path::Path>,
    already_exited: bool,
) {
    let settle = settle_before_probe(already_exited);
    if !settle.is_zero() {
        std::thread::sleep(settle);
    }
    let exe = origin
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::current_exe().ok());
    #[cfg(target_os = "windows")]
    let renamed = renamed_daemon_candidate(install_flavour(origin));
    #[cfg(not(target_os = "windows"))]
    let renamed: Option<PathBuf> = None;
    verify_binary_at(
        outcome,
        expected_version,
        exe.as_deref(),
        renamed.as_deref(),
    );
}

/// [`verify_new_binary`] with both places handed in: `exe`, and where the install
/// folder's rename put it (Windows only).
fn verify_binary_at(
    outcome: &mut InstallOutcome,
    expected_version: &str,
    exe: Option<&Path>,
    renamed: Option<&Path>,
) {
    #[cfg(not(target_os = "windows"))]
    let _ = renamed;
    if let Some(p) = exe {
        outcome.new_binary_path = Some(p.display().to_string());
        match version_said_by(p) {
            Ok(version) => {
                outcome.new_binary_version = Some(version.clone());
                if version_matches(&version, expected_version) {
                    outcome.status = InstallStatus::SucceededVerified;
                    outcome.note = format!("new binary at {} reports {version}", p.display());
                } else {
                    outcome.status = InstallStatus::SucceededUnverified;
                    outcome.note = format!(
                        "new binary at {} reports {version} but expected {expected_version}",
                        p.display()
                    );
                    #[cfg(target_os = "windows")]
                    try_renamed_dir_fallback(outcome, expected_version, Some(p), renamed);
                }
            }
            // One that another program has open too: the installer went through,
            // and nothing says that this is not the release.
            Err(why) => {
                outcome.status = InstallStatus::SucceededUnverified;
                outcome.note = why;
                #[cfg(target_os = "windows")]
                try_renamed_dir_fallback(outcome, expected_version, Some(p), renamed);
            }
        }
    } else {
        outcome.status = InstallStatus::SucceededUnverified;
        outcome.note = "could not resolve own current_exe path".into();
        #[cfg(target_os = "windows")]
        try_renamed_dir_fallback(outcome, expected_version, None, renamed);
    }
}

/// What `exe --version` says, or why that is not known, in the record's words.
/// Within [`VERSION_BUDGET`], and never waiting for another program that has
/// `exe` open ([`run_and_read`]).
#[cfg(target_os = "windows")]
fn version_said_by(exe: &Path) -> Result<String, String> {
    let stdout = std::process::Stdio::piped();
    let (answer, said) = run_and_read(exe, &["--version"], VERSION_BUDGET, stdout);
    match answer {
        Ok(()) => Ok(said.trim().to_string()),
        Err(why) => Err(format!("new binary `--version`: {why}")),
    }
}

/// What `exe --version` says, or why that is not known, in the record's words.
#[cfg(not(target_os = "windows"))]
fn version_said_by(exe: &Path) -> Result<String, String> {
    match std::process::Command::new(exe).arg("--version").output() {
        Ok(out) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) => Err(format!(
            "new binary `--version` exited {}",
            out.status.code().unwrap_or(-1)
        )),
        Err(e) => Err(format!("could not exec new binary --version: {e}")),
    }
}

/// The one retry of an installer this watcher has just killed, through `spawn`.
///
/// #5122 — it names no release, so the run never gets `REINSTALL=ALL`. A kill
/// between the product's registration and the commit leaves the product in the
/// registry, but Windows Installer undoes that install first, and Microsoft says of
/// `REINSTALL` for a product that is not installed that nothing is installed then.
/// The removal of the old product would still run. Where the kill came after the
/// commit, this run replaces nothing, and the next check finishes it.
#[cfg(target_os = "windows")]
fn retry_killed_installer(
    installer_path: &Path,
    origin: Option<&Path>,
    spawn: impl FnOnce(&Path, crate::updater::WindowsInstallFlavour, Option<&str>) -> Result<u32>,
) -> Result<u32> {
    spawn(installer_path, install_flavour(origin), None)
}

/// The way from before #5379, with `ROOMLERD_WATCHER_ONLY_OURS=0` alone
/// ([`stuck_install`] otherwise).
///
/// Windows wedge recovery: the initial msiexec sat past
/// [`INSTALLER_BUDGET`] without exiting. Field pattern (3/3 on the
/// dev host, rc.226→rc.232): the client msiexec is alive but inert,
/// the service is already stopped, and a manual "kill every msiexec,
/// re-run the staged MSI" recovered every single time — the re-run
/// completes in under a minute. Automate exactly that, once.
///
/// The population sweep (not just our PID) matters: the Windows
/// Installer service's own msiexec worker can outlive the client and
/// keep the machine-wide `_MSIExecute` mutex held, which would wedge
/// the retry the same way. Killing mid-transaction is safe here
/// because the retry re-enters Windows Installer, which rolls back /
/// completes any suspended state before installing (observed in all
/// three manual recoveries).
///
/// The answer is #5125's: whether the retry was wedged too, and ended. No other way
/// to end here says what this release does to the device.
#[cfg(target_os = "windows")]
fn recover_wedged_install(
    wedged_pid: u32,
    installer_path: &std::path::Path,
    expected_version: &str,
    origin: Option<&std::path::Path>,
    outcome: &mut InstallOutcome,
) -> bool {
    tracing::error!(
        wedged_pid,
        budget_s = INSTALLER_BUDGET.as_secs(),
        "installer wedged — killing msiexec and retrying the staged installer once"
    );
    outcome.note = format!(
        "installer wedged (no exit in {}s); killing msiexec and retrying once",
        INSTALLER_BUDGET.as_secs()
    );
    let _ = write_outcome(outcome);

    run_recovery_cmd(
        "taskkill.exe",
        &["/F", "/T", "/PID", &wedged_pid.to_string()],
    );
    std::thread::sleep(RECOVERY_PAUSE);
    run_recovery_cmd("taskkill.exe", &["/F", "/IM", "msiexec.exe"]);
    std::thread::sleep(RECOVERY_PAUSE);

    // #2107 — the one log that names the action this attempt stopped in.
    let kept_note = crate::logging::log_dir()
        .and_then(|dir| {
            let log = PathBuf::from(format!("{}.log", installer_path.display()));
            keep_wedged_log(&log, &dir)
        })
        .map_or_else(String::new, |kept| {
            tracing::warn!(path = %kept.display(), "kept the wedged attempt's MSI log");
            format!(
                "; the wedged attempt's MSI log is kept at {}",
                kept.display()
            )
        });

    // Spawn the retry against the ORIGIN install's flavour — a
    // staged-copy watcher's own path would classify PerUser and take
    // the non-elevated msiexec path, which a perMachine MSI rejects
    // (the 2026-05-15 wizard-class 1625 failure).
    //
    // #5113 — it reads the live SystemContext switch again, and is not told
    // what it was before the first try: off by now can be a person's doing,
    // and stays off. It can also be the first try's own rollback, where the
    // MSI's DLL did not load; that mode is lost (docs/installation.md).
    let retry_pid = match retry_killed_installer(
        installer_path,
        origin,
        crate::updater::spawn_installer_as_flavour,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            outcome.status = InstallStatus::Timeout;
            outcome.note = format!("installer wedged; retry spawn failed: {e:#}{kept_note}");
            tracing::error!(error = %e, "retry spawn after wedge failed");
            return false;
        }
    };
    outcome.installer_pid = retry_pid;
    let _ = write_outcome(outcome);
    let mut wedged_twice = false;
    match wait_for_pid(retry_pid, INSTALLER_BUDGET) {
        WaitOutcome::Exited(code) if installer_went_through(code) => {
            outcome.installer_exit_code = Some(code);
            // `false`: this is the wedge-recovery retry, where we genuinely
            // waited on msiexec. That is exactly the case POST_INSTALL_SETTLE
            // was written for — cargo-wix can fsync after process exit — so the
            // pause is kept here.
            verify_new_binary(outcome, expected_version, origin, false);
            note_reboot_asked(outcome, code);
            outcome.note = format!(
                "recovered by kill+retry after initial {}s wedge; {}",
                INSTALLER_BUDGET.as_secs(),
                outcome.note
            );
            tracing::info!("retry after wedge succeeded");
        }
        WaitOutcome::Exited(code) => {
            outcome.installer_exit_code = Some(code);
            outcome.status = InstallStatus::InstallerFailed;
            outcome.note = format!("retry after wedge exited with {code}");
            tracing::error!(exit = code, "retry after wedge failed");
        }
        WaitOutcome::AlreadyGone => {
            verify_new_binary(outcome, expected_version, origin, false);
            verdict_with_no_exit_code(outcome);
            outcome.note = format!("retry after wedge: {}", outcome.note);
            tracing::warn!(status = ?outcome.status, "retry was gone before its exit could be read");
        }
        WaitOutcome::Timeout => {
            run_recovery_cmd(
                "taskkill.exe",
                &["/F", "/T", "/PID", &retry_pid.to_string()],
            );
            outcome.status = InstallStatus::Timeout;
            outcome.note = format!(
                "retry also wedged (no exit in {}s); killed — see the msiexec /l*v log next to the MSI",
                INSTALLER_BUDGET.as_secs()
            );
            tracing::error!("retry after wedge also timed out");
            wedged_twice = true;
        }
        WaitOutcome::Error(e) => {
            outcome.status = InstallStatus::Timeout;
            outcome.note = format!("waiting for retry installer pid: {e}");
            tracing::error!(error = %e, "retry installer wait failed");
        }
    }
    outcome.note.push_str(&kept_note);
    wedged_twice
}

/// #2107 — a wedged attempt's log, copied out of the staging dir: the startup sweep
/// removes that dir hours later. Two slots, so a host that wedges on every update
/// keeps the last two and nothing piles up. Best effort, and returns where it landed.
#[cfg(any(target_os = "windows", test))]
fn keep_wedged_log(log: &std::path::Path, dir: &std::path::Path) -> Option<PathBuf> {
    if !log.is_file() {
        return None;
    }
    let (kept, before) = (dir.join("msi-wedged.log"), dir.join("msi-wedged.prev.log"));
    // FR-145 P2 — in a process that holds its `service-logs`, by handle: the
    // slot before by the file's own handle, the copy written whole.
    // The retry waits behind this, so a log that another program has open is left.
    #[cfg(windows)]
    {
        let soon = || Deadline::after(LOG_ASKS);
        let bytes = no_wait::read(log, soon()).ok()?;
        if let Some((held, name)) = crate::logging::held_logs::held_file(&kept) {
            let _ = held.rename_file(name, "msi-wedged.prev.log");
            held.write_file(name, &bytes).ok()?;
        } else {
            let _ = no_wait::rename_by_path(&kept, &before, soon());
            no_wait::write(&kept, &bytes, soon()).ok()?;
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::rename(&kept, before);
        std::fs::copy(log, &kept).ok()?;
    }
    Some(kept)
}

/// How long each step of [`keep_wedged_log`] asks for a log that another program has
/// open: there are three.
#[cfg(windows)]
const LOG_ASKS: Duration = Duration::from_millis(500);

/// The program a recovery step runs: the tool's full path in the system folder,
/// like the daemon's other system tools (FR-129, `no_wait::windows_tool`).
#[cfg(target_os = "windows")]
fn recovery_program(tool: &str) -> PathBuf {
    no_wait::windows_tool(tool)
}

/// Spawn a recovery shell-out, log its exit code, never fail the
/// watcher on it. taskkill exit codes are informational here (128 =
/// no such process — already gone, which is fine). There is one try of each, so
/// a tool that another program has open is asked for as a file of ours is
/// ([`HELD_WAIT`]).
#[cfg(target_os = "windows")]
fn run_recovery_cmd(cmd: &str, args: &[&str]) {
    use std::os::windows::process::CommandExt;
    // FR-169 — a console of its own with no window, whatever console the
    // watcher has (#4302 gives it one with no window; a tool started from a
    // process with none would open one on the signed-in person's screen).
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut tool = std::process::Command::new(recovery_program(cmd));
    tool.args(args).creation_flags(CREATE_NO_WINDOW);
    match no_wait::output_kept(&mut tool, Deadline::after(HELD_WAIT)) {
        Ok(out) => {
            tracing::info!(cmd, ?args, code = out.status.code(), "recovery command ran");
        }
        Err(e) => {
            tracing::warn!(cmd, ?args, error = %e, "recovery command failed to spawn");
        }
    }
}

/// Make sure the perMachine SCM service is running before the watcher
/// exits. Every observed wedge left the service STOPPED (msiexec never
/// reached StartServices), and nothing else restarts it until a
/// reboot: the host's own stop is a clean one, so the SCM's recovery
/// actions never fire.
///
/// Best-effort by design: on an attended host whose console user is not
/// an administrator, the updater — and therefore this watcher — runs in
/// a worker whose token lacks SERVICE_START on a LocalSystem service.
/// The verdict records that honestly ([`ServiceVerdict::Denied`])
/// instead of pretending the net exists where it can't act.
///
/// A per-user device has a task instead: [`relaunch_user_daemon`] (FR-150 P1b),
/// or with [`WATCHER_RELAUNCH_ENV`] `=0`, [`start_user_daemon_after_a_failure`].
#[cfg(target_os = "windows")]
fn ensure_service_running(
    outcome: &mut InstallOutcome,
    flavour: crate::updater::WindowsInstallFlavour,
    origin: Option<&Path>,
    failed: Option<&rolled_back_mode::FailedInstall>,
    starter: Option<starter::Held>,
) {
    if flavour != crate::updater::WindowsInstallFlavour::PerMachine {
        if watcher_relaunch_wanted(std::env::var(WATCHER_RELAUNCH_ENV).ok().as_deref()) {
            settle_user_daemon(outcome, origin, starter);
        } else {
            start_user_daemon_after_a_failure(outcome);
        }
        return;
    }
    let name = crate::win_service::NEW_SERVICE_NAME;
    let began = std::time::Instant::now();
    // #5098 — and a service the install left unregistered is registered again,
    // when the updater read it registered before the install.
    let before = missing_service::handed_over();
    let mut host = missing_service::Registrar::of(ScmService { name }, before.as_ref());
    let wanted = watcher_relaunch_wanted(std::env::var(WATCHER_RELAUNCH_ENV).ok().as_deref());
    let (settle, missing) = missing_service::settle_or_register(
        name,
        &mut host,
        before.as_ref(),
        wanted,
        || began.elapsed(),
        std::thread::sleep,
        |so_far| {
            outcome.missing_service = Some(so_far.clone());
            let _ = write_outcome(outcome);
        },
    );
    tracing::info!(
        service = name,
        verdict = settle.verdict.words(),
        starts = settle.starts,
        seen = %settle.trail(),
        "post-install service check"
    );
    outcome.note = with_note(
        &outcome.note,
        &service_note(name, &settle, missing.as_ref()),
    );
    outcome.missing_service = missing;

    // #5098 — and a service that stayed registered through a rollback may have
    // lost the mode it ran in.
    if let Some(failed) = failed.filter(|_| outcome.missing_service.is_none()) {
        let again = rolled_back_mode::put_the_mode_back(
            name,
            &mut host,
            wanted,
            failed,
            || began.elapsed(),
            std::thread::sleep,
            |said| {
                if let Some(said) = said {
                    tracing::info!(service = name, said, "post-install SystemContext check");
                    outcome.note = with_note(&outcome.note, &said);
                }
                let _ = write_outcome(outcome);
            },
        );
        if let Some(settle) = again {
            outcome.note = with_note(&outcome.note, &service_note(name, &settle, None));
        }
    }
}

/// What the record's note says of the service: how it ended, and (#5098) that the
/// install had left none.
#[cfg(any(target_os = "windows", test))]
fn service_note(name: &str, settle: &ServiceSettle, missing: Option<&MissingService>) -> String {
    let ended = format!("service {name}: {}", settle.describe());
    match missing {
        None => ended,
        Some(missing) => format!(
            "{ended}; it was missing after the install and {} ({})",
            if missing.registered {
                "is registered again"
            } else {
                "was not registered again"
            },
            missing.steps.join("; ")
        ),
    }
}

/// #3292 — a per-user daemon has left for this installer, and only a successful
/// install has a `service install` whose one-shot triggers bring it back. A failed
/// one can have run nothing at all: msiexec exits 1618 while another install holds
/// the machine's mutex, so no rollback action had a turn, and the old task fires at
/// the next sign-in. Harmless if a rollback already started it: `IgnoreNew` drops
/// this one. This runs in the watcher of the release being updated FROM, so the
/// first update onto this code does not have it.
///
/// FR-150 P1b: the per-user arm with [`WATCHER_RELAUNCH_ENV`] `=0` only;
/// [`relaunch_user_daemon`] otherwise.
#[cfg(target_os = "windows")]
fn start_user_daemon_after_a_failure(outcome: &mut InstallOutcome) {
    if !user_daemon_needs_a_start(&outcome.status) {
        return;
    }
    let said = match crate::service::start() {
        Ok(()) => {
            tracing::info!("the install failed: asked the task to start the daemon");
            "asked the task to start the daemon".to_string()
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the install failed, and the daemon could not be started");
            format!("could not start the daemon: {e:#}")
        }
    };
    if !outcome.note.is_empty() {
        outcome.note.push_str("; ");
    }
    outcome.note.push_str(&said);
}

/// Exit 0 means the new task is registered, verified or not, and its one-shots do
/// this. A start from here would race Restart Manager's late stop (#2711).
///
/// FR-150 P1b: and an install that did not go through starts the relaunch at
/// its first rung, with no wait for a one-shot it may never have registered.
#[cfg(any(target_os = "windows", test))]
fn user_daemon_needs_a_start(status: &InstallStatus) -> bool {
    matches!(
        status,
        InstallStatus::InstallerFailed | InstallStatus::Timeout
    )
}

// ─── FR-150 P1b — the watcher owns the per-user relaunch ────────────────────
//
// #3507: a successful per-user install that registered nothing (its account
// could not replace the task an elevated install had registered) left the
// device offline until the next sign-in, while the record said
// `SucceededVerified`. The per-Machine arm above has always settled the
// service after every verdict; this gives the per-user arm the same contract:
// after every verdict the daemon runs, or the record says why not. Everything
// up to the OS calls is pure and runs in the tests on every OS
// ([`UserDaemonHandle`] is the seam).

/// FR-150 P1b's kill switch: `ROOMLERD_WATCHER_RELAUNCH=0` in the daemon's
/// environment, which the watcher inherits, keeps the per-user arm master's:
/// a start only after a failure ([`start_user_daemon_after_a_failure`]).
/// #5098: and the per-Machine arm registers no missing service. There it counts
/// in the service's own `Environment` as well
/// ([`missing_service::ServiceBefore`]): an attended worker's watcher does not
/// inherit that block.
pub const WATCHER_RELAUNCH_ENV: &str = "ROOMLERD_WATCHER_RELAUNCH";

/// Past the first one-shot, which fires 60 s after `RegisterAutostart`
/// (`service.rs`'s `start_soon_triggers`), with room for a slow guest.
#[cfg(any(target_os = "windows", test))]
const USER_DAEMON_FIRST_WAIT: Duration = Duration::from_secs(120);

/// How long the daemon gets to come up after each rung's start.
#[cfg(any(target_os = "windows", test))]
const USER_DAEMON_RUNG_WAIT: Duration = Duration::from_secs(30);

/// #5378 — when the first rung asks the task a second time, within its
/// [`USER_DAEMON_RUNG_WAIT`]. The daemon a rollback started has ended by then: it
/// leaves before it does anything, and was gone about a second after the first
/// request where that was read.
#[cfg(any(target_os = "windows", test))]
const USER_DAEMON_ASK_AGAIN: Duration = Duration::from_secs(3);

/// How often the ladder looks.
#[cfg(any(target_os = "windows", test))]
const USER_DAEMON_LOOK_EVERY: Duration = Duration::from_secs(1);

/// The installed binary's `service install` (a handful of `schtasks` calls).
#[cfg(target_os = "windows")]
const USER_REGISTER_BUDGET: Duration = Duration::from_secs(60);

/// Anything but `0` keeps the ladder: unset is the default.
#[cfg(any(target_os = "windows", test))]
fn watcher_relaunch_wanted(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

/// What the ladder asks of the host: [`UserDaemon`] on Windows, a scripted
/// host in the tests.
#[cfg(any(target_os = "windows", test))]
trait UserDaemonHandle {
    /// #5362 — the process that started this watcher has ended, now or within
    /// `budget`. So it has where the watcher was told of none ([`starter`]).
    fn starter_ended(&mut self, budget: Duration) -> bool;
    /// A daemon for this config holds its stop event.
    fn up(&mut self) -> bool;
    /// `service start`: a `/Run` of the account's task.
    fn start(&mut self) -> Result<(), String>;
    /// The installed binary's `service install`.
    fn register(&mut self) -> Result<(), String>;
    /// The installed launcher, outside its task (D2).
    fn launch(&mut self) -> Result<(), String>;
}

/// Look until the daemon is up or `budget` has passed since the call.
#[cfg(any(target_os = "windows", test))]
fn came_up(
    host: &mut impl UserDaemonHandle,
    budget: Duration,
    elapsed: &impl Fn() -> Duration,
    sleep: &impl Fn(Duration),
) -> bool {
    let until = elapsed() + budget;
    loop {
        if host.up() {
            return true;
        }
        if elapsed() >= until {
            return false;
        }
        sleep(USER_DAEMON_LOOK_EVERY);
    }
}

/// One rung's answer, as the record keeps it.
#[cfg(any(target_os = "windows", test))]
fn rung_answer(rung: &str, answer: Result<(), String>) -> String {
    match answer {
        Ok(()) => format!("{rung}: asked"),
        Err(e) => format!("{rung}: {e}"),
    }
}

/// FR-150 P1b — the per-user relaunch, after every verdict.
///
/// An install that went through gets [`USER_DAEMON_FIRST_WAIT`] for its own
/// one-shot, so no start of ours races Restart Manager's late stop (#2711);
/// one that did not starts at the first rung, as #3292's start did, unless a
/// daemon already runs (a rollback's start). Then, each with
/// [`USER_DAEMON_RUNG_WAIT`]: `service start`; `service install` and
/// `service start`; the launcher itself. The first rung after which a daemon
/// holds its stop event ends the ladder, and every rung taken is in the
/// answer.
///
/// #5362 — an install that did not go through can be over before the process that
/// began it, a daemon that is leaving. So that one is waited for first, for
/// [`starter::WAITED_FOR`] at most, and while it runs no daemon counts as up:
/// `so_far` gets that for the record after [`starter::ENDS_WITHIN`], and once more
/// right before a daemon is started (`failed_lately`'s rule). Past the whole wait
/// the task is registered again, for its own starts, which come later.
///
/// #5378 — the task answers "started" to a start it drops, and it drops every one
/// while a daemon of its own is still ending: the one a rollback started, which
/// leaves again (`daemon_error::InstallInFlight`). So where the task took the first
/// rung's start and no daemon is up after [`USER_DAEMON_ASK_AGAIN`], it is asked once
/// more, within the same wait. A daemon that is only slow to come up is the task's one
/// instance (`IgnoreNew`), and the task drops that second start.
#[cfg(any(target_os = "windows", test))]
fn relaunch_user_daemon(
    went_through: bool,
    host: &mut impl UserDaemonHandle,
    elapsed: impl Fn() -> Duration,
    sleep: impl Fn(Duration),
    mut so_far: impl FnMut(&InstallDaemon),
) -> InstallDaemon {
    let running = |how: &str, rungs: Vec<String>| InstallDaemon {
        running: true,
        how: Some(how.to_string()),
        rungs,
    };
    let down = |rungs: &[String]| InstallDaemon {
        running: false,
        how: None,
        rungs: rungs.to_vec(),
    };
    let mut rungs = Vec::new();
    if !went_through && !host.starter_ended(starter::ENDS_WITHIN) {
        rungs.push(format!(
            "the program that began the update has not ended after {} s",
            starter::ENDS_WITHIN.as_secs()
        ));
        so_far(&down(&rungs));
        #[allow(
            clippy::unchecked_time_subtraction,
            reason = "two constants, 240 s and 32 s"
        )]
        if !host.starter_ended(starter::WAITED_FOR - starter::ENDS_WITHIN) {
            rungs.push(format!(
                "nor after {} s, so no daemon can be started yet",
                starter::WAITED_FOR.as_secs()
            ));
            let registered = host.register();
            let starts_later = registered.is_ok();
            rungs.push(rung_answer("service install", registered));
            if starts_later {
                rungs.push(
                    "the task starts the daemon by itself within 10 minutes, once that program \
                     has ended"
                        .into(),
                );
            }
            return down(&rungs);
        }
        rungs.push(format!("it ended after {} s", elapsed().as_secs()));
        so_far(&down(&rungs));
    }
    let first_wait = if went_through {
        USER_DAEMON_FIRST_WAIT
    } else {
        Duration::ZERO
    };
    if came_up(host, first_wait, &elapsed, &sleep) {
        return running(InstallDaemon::BY_THE_TASK, rungs);
    }
    if went_through {
        rungs.push(format!(
            "not up {} s after the install",
            USER_DAEMON_FIRST_WAIT.as_secs()
        ));
    }
    let not_up = || format!("not up {} s later", USER_DAEMON_RUNG_WAIT.as_secs());

    let asked = host.start();
    let taken = asked.is_ok();
    rungs.push(rung_answer("service start", asked));
    let until = elapsed() + USER_DAEMON_RUNG_WAIT;
    if taken && !came_up(host, USER_DAEMON_ASK_AGAIN, &elapsed, &sleep) {
        rungs.push(rung_answer(
            &format!(
                "service start again after {} s",
                USER_DAEMON_ASK_AGAIN.as_secs()
            ),
            host.start(),
        ));
    }
    if came_up(host, until.saturating_sub(elapsed()), &elapsed, &sleep) {
        return running(InstallDaemon::STARTED_THROUGH_THE_TASK, rungs);
    }
    rungs.push(not_up());

    rungs.push(rung_answer("service install", host.register()));
    rungs.push(rung_answer("service start", host.start()));
    if came_up(host, USER_DAEMON_RUNG_WAIT, &elapsed, &sleep) {
        return running(InstallDaemon::AFTER_THE_TASK_WAS_REGISTERED_AGAIN, rungs);
    }
    rungs.push(not_up());

    rungs.push(rung_answer("the launcher", host.launch()));
    if came_up(host, USER_DAEMON_RUNG_WAIT, &elapsed, &sleep) {
        return running(InstallDaemon::OUTSIDE_ITS_TASK, rungs);
    }
    rungs.push(not_up());
    down(&rungs)
}

/// One verb of the installed binary, in a console of its own with no window (FR-169:
/// a console program started from a process with none opens one on the signed-in
/// person's screen), for at most `budget`: past it the child is ended. Where another
/// program has `exe` or a library beside it open, it is asked for again first, for at
/// most [`HELD_WAIT`] and no longer than `budget`: then nothing is started
/// ([`NotDone::in_use`]). `Err` says
/// why it did not start, how long it was given, or its exit code with the last line
/// it wrote.
#[cfg(target_os = "windows")]
fn run_bounded(exe: &Path, args: &[&str], budget: Duration) -> Result<(), NotDone> {
    run_and_read(exe, args, budget, std::process::Stdio::null()).0
}

/// Why a verb of the installed binary was not done.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct NotDone {
    /// Another program had the binary open, and nothing was started: the step is
    /// still to be made.
    in_use: bool,
    /// In the record's words.
    why: String,
}

#[cfg(any(target_os = "windows", test))]
impl From<String> for NotDone {
    fn from(why: String) -> Self {
        Self { in_use: false, why }
    }
}

#[cfg(any(target_os = "windows", test))]
impl std::fmt::Display for NotDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// [`run_bounded`], and what the child wrote on its stdout, when `stdout` is a
/// pipe: also what it wrote before it was ended. It runs in the folder of its own
/// exe. This process has the libraries there open until the child has ended.
#[cfg(target_os = "windows")]
fn run_and_read(
    exe: &Path,
    args: &[&str],
    budget: Duration,
    stdout: std::process::Stdio,
) -> (Result<(), NotDone>, String) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = exe.parent().filter(|dir| dir.is_absolute()) {
        cmd.current_dir(dir);
    }
    let until = Deadline::after(budget.min(HELD_WAIT));
    let libraries = crate::held_files::LOADED_AT_ITS_START;
    let folder = exe.parent().unwrap_or(exe);
    let kept = no_wait::keep(exe, no_wait::Use::Start, until)
        .and_then(|program| Ok((program, no_wait::keep_open(folder, &libraries, until)?)));
    let (kept, _libraries) = match kept {
        Ok(kept) => kept,
        Err(e) => {
            let not = NotDone {
                in_use: true,
                why: format!("{} was not started: {e}", exe.display()),
            };
            return (Err(not), String::new());
        }
    };
    let started = cmd.spawn();
    drop(kept);
    let mut child = match started {
        Ok(child) => child,
        Err(e) => {
            let why = format!("could not run {}: {e}", exe.display());
            return (Err(why.into()), String::new());
        }
    };
    let out = child.stdout.take().map(ReadAside::start);
    let err = child.stderr.take().map(ReadAside::start);
    let began = std::time::Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if began.elapsed() < budget => std::thread::sleep(Duration::from_millis(250)),
            Ok(None) => {
                let _ = child.kill();
                break Err(format!("no answer in {} s", budget.as_secs()).into());
            }
            Err(e) => break Err(format!("waiting for it: {e}").into()),
        }
    };
    let said = out.map(ReadAside::said).unwrap_or_default();
    let answer = ended.and_then(|status| {
        if status.success() {
            return Ok(());
        }
        let wrote = err.map(ReadAside::said).unwrap_or_default();
        let last = wrote
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or("");
        Err(format!("exit {}: {last}", status.code().unwrap_or(-1)).into())
    });
    (answer, said)
}

/// A child's pipe, read on a thread of its own as it fills: a full one would hold
/// the child up, and a process the child started can keep it open after the child
/// has ended.
#[cfg(target_os = "windows")]
struct ReadAside {
    thread: std::thread::JoinHandle<()>,
    so_far: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(target_os = "windows")]
impl ReadAside {
    /// How long [`Self::said`] waits for the pipe's end.
    const REST: Duration = Duration::from_secs(2);

    fn start(mut pipe: impl std::io::Read + Send + 'static) -> Self {
        let so_far = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let into = so_far.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut all) = into.lock() {
                    all.extend_from_slice(&buf[..n]);
                }
            }
        });
        Self { thread, so_far }
    }

    /// Everything the child wrote, once it has ended.
    fn said(self) -> String {
        let began = std::time::Instant::now();
        while !self.thread.is_finished() && began.elapsed() < Self::REST {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.so_far
            .lock()
            .map(|all| String::from_utf8_lossy(&all).into_owned())
            .unwrap_or_default()
    }
}

/// The Windows host of the ladder: this person's daemon for the default
/// config, and the binary the install laid down.
#[cfg(target_os = "windows")]
struct UserDaemon {
    /// The daemon's stop event (FR-97 P4d): held means it runs. `Local\`, in
    /// the person's session, where this watcher runs too.
    stop_event: String,
    /// The installed `roomlerd.exe`. Never this watcher's own image: that is a
    /// copy in the staging folder, and a task registered from it would name a
    /// launcher in `%TEMP%`.
    exe: PathBuf,
    /// #5362 — the process that started this watcher.
    starter: Option<starter::Held>,
}

#[cfg(target_os = "windows")]
impl UserDaemon {
    fn resolve(
        origin: Option<&Path>,
        new_binary: Option<&str>,
        starter: Option<starter::Held>,
    ) -> Result<Self> {
        let config = crate::config::default_config_path()?;
        let stop_event = crate::win_service::stop_event::user_stop_event_name(
            &crate::instance_lock::instance_id(&config),
        );
        let exe = match (origin, new_binary) {
            (Some(o), _) => o.to_path_buf(),
            (None, Some(n)) => PathBuf::from(n),
            (None, None) => std::env::current_exe()?,
        };
        Ok(Self {
            stop_event,
            exe,
            starter,
        })
    }
}

#[cfg(target_os = "windows")]
impl UserDaemonHandle for UserDaemon {
    fn starter_ended(&mut self, budget: Duration) -> bool {
        self.starter.as_ref().is_none_or(|it| it.ended(budget))
    }

    fn up(&mut self) -> bool {
        crate::win_service::stop_event::user_stop_event_held(&self.stop_event)
    }

    fn start(&mut self) -> Result<(), String> {
        crate::service::start().map_err(|e| format!("{e:#}"))
    }

    fn register(&mut self) -> Result<(), String> {
        run_bounded(&self.exe, &["service", "install"], USER_REGISTER_BUDGET).map_err(|e| e.why)
    }

    fn launch(&mut self) -> Result<(), String> {
        // The task's own command line (`service.rs`'s `render_task_xml`), so a
        // daemon started here is told apart from the task's by nothing but its
        // parent, and the next `service start` puts it back under its task.
        let launcher = self.exe.with_file_name("roomlerdw.exe");
        let exe = if launcher.is_file() {
            launcher
        } else {
            self.exe.clone()
        };
        crate::win_service::companion_spawn::spawn_detached_no_inherit(
            &exe,
            &["run", "--supervisor", "task"],
            Deadline::after(HELD_WAIT),
        )
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
    }
}

/// FR-150 P1b — the per-user arm: the ladder, and its answer in the record.
#[cfg(target_os = "windows")]
fn settle_user_daemon(
    outcome: &mut InstallOutcome,
    origin: Option<&Path>,
    starter: Option<starter::Held>,
) {
    let went_through = !user_daemon_needs_a_start(&outcome.status);
    let resolved = UserDaemon::resolve(origin, outcome.new_binary_path.as_deref(), starter);
    let mut host = match resolved {
        Ok(host) => host,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the per-user daemon cannot be looked at: the relaunch is master's");
            start_user_daemon_after_a_failure(outcome);
            return;
        }
    };
    let began = std::time::Instant::now();
    let found = relaunch_user_daemon(
        went_through,
        &mut host,
        || began.elapsed(),
        std::thread::sleep,
        |so_far| {
            tracing::warn!(
                rungs = so_far.rungs.join("; "),
                "post-install: the program that began the update is slow to end (#5362)"
            );
            outcome.daemon = Some(so_far.clone());
            let _ = write_outcome(outcome);
        },
    );
    let rungs = found.rungs.join("; ");
    if found.running {
        tracing::info!(
            how = found.how.as_deref().unwrap_or("-"),
            rungs,
            "post-install: the per-user daemon runs"
        );
    } else {
        tracing::warn!(
            rungs,
            "post-install: NO per-user daemon runs after the install (FR-150)"
        );
    }
    outcome.daemon = Some(found);
}

// ─── #2711 — settle the service, never probe it once ─────────────────────────
//
// Field, 2026-10-22, CORPLAP-1 (0.4.149 → 0.4.151): the install finished at
// 08:15:42.7 and the new service host was running, when Restart Manager — in
// msiexec's "restart previously shut down applications" step — stopped it
// again at 08:15:45.16 (RestartManager event 10002) and never restored it
// (no 10003). The stop took 8.4 s. At 08:15:52.53, one second before it
// completed, the watcher's single `sc start` got 1056 — which the SCM answers
// for a STOP_PENDING service too, since it still holds an instance — and
// recorded "already running". The host stayed down 30 minutes, until a
// person started it. On 10-19 the same late stop had landed 1 s after the
// new host started, and RM's own restore brought it back after 10 s: two of
// ~20 updates on that host, and timing alone decided which way each went.
//
// So the watcher reads the STATE, never a start's exit code; waits out a
// transition someone else has in flight; starts what it finds stopped; and
// believes RUNNING only once it has held. Everything up to the SCM calls is
// pure and runs in the tests on every OS ([`ServiceHandle`] is the seam).

/// How long the watcher keeps the service under watch once the installer
/// has exited. A stop already in flight runs the host's whole stop path —
/// #1683's 8 s graceful budget for the worker, then a terminate — and a
/// start the SCM's own; two minutes covers both, with the bounded starts.
#[cfg(any(target_os = "windows", test))]
const SERVICE_SETTLE_BUDGET: Duration = Duration::from_secs(120);

/// How long the service must read RUNNING, unbroken, before the watcher
/// believes it. A single RUNNING read proves only that no stop had reached
/// the SCM yet: on 2026-10-22 Restart Manager's arrived 3.9 s after the new
/// host started.
#[cfg(any(target_os = "windows", test))]
const SERVICE_STABLE_FOR: Duration = Duration::from_secs(15);

/// Between two reads of the service.
#[cfg(any(target_os = "windows", test))]
const SERVICE_POLL: Duration = Duration::from_millis(500);

/// Starts the watcher makes before it gives up on a service that keeps
/// stopping. A host that dies at start belongs to the SCM's recovery
/// actions (`win_service::apply_recovery_actions`), not to a loop here.
#[cfg(any(target_os = "windows", test))]
const MAX_SERVICE_STARTS: u32 = 3;

/// One read of the SCM service, as the watcher sees it.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceLook {
    Running,
    Stopped,
    StartPending,
    /// The #2711 read: a stop that is still in flight. `StartService`
    /// answers 1056 for it, exactly as for a running service.
    StopPending,
    /// PAUSED, PAUSE_PENDING or CONTINUE_PENDING — the host accepts no
    /// pause, so somebody else's transition, waited out like the others.
    Paused,
    /// No such service: an uninstall removed it, or (#5098) the install left
    /// none.
    Missing,
    /// Deleted, and still held by its host or by a handle somewhere (1072):
    /// there to open, gone once that lets go. Nothing to settle or to start.
    Marked,
    /// The SCM would not answer this token, or could not be reached.
    Unreadable,
}

#[cfg(any(target_os = "windows", test))]
impl ServiceLook {
    /// A service by that name is registered, whatever it is doing.
    fn registered(self) -> bool {
        match self {
            Self::Running
            | Self::Stopped
            | Self::StartPending
            | Self::StopPending
            | Self::Paused => true,
            Self::Missing | Self::Marked | Self::Unreadable => false,
        }
    }
}

/// Why the watcher stopped watching.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceVerdict {
    /// RUNNING, unbroken, for [`SERVICE_STABLE_FOR`].
    Running,
    /// RUNNING when the budget ran out, but not yet for the whole window.
    RunningBriefly,
    /// STOPPED with every start spent, or when the budget ran out.
    Stopped,
    /// Still mid-transition when the budget ran out.
    Unsettled,
    NotInstalled,
    Unreadable,
    /// `ERROR_SERVICE_DISABLED` (1058): somebody disabled it; not ours to undo.
    Disabled,
    /// `ERROR_ACCESS_DENIED` (5): this context lacks SERVICE_START.
    Denied,
}

#[cfg(any(target_os = "windows", test))]
impl ServiceVerdict {
    fn words(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::RunningBriefly => "running, but not yet held for the stability window",
            Self::Stopped => "STOPPED — could not start it",
            Self::Unsettled => "still changing state when the watch ended",
            Self::NotInstalled => "NOT REGISTERED",
            Self::Unreadable => "unreadable (the SCM would not answer this context)",
            Self::Disabled => "disabled — not starting",
            Self::Denied => "access denied (watcher context lacks SERVICE_START)",
        }
    }
}

/// The next move of the settle loop.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
enum ServiceStep {
    /// Read again after [`SERVICE_POLL`].
    Wait,
    /// The service is STOPPED: start it.
    Start,
    Done(ServiceVerdict),
}

/// The decision, from one read and the watch so far. Pure.
///
/// ⚠️ A RUNNING read is never enough on its own (see
/// [`SERVICE_STABLE_FOR`]), and no transition is ever cut short: a
/// STOP_PENDING service is waited out until it reads STOPPED, and only
/// then started.
#[cfg(any(target_os = "windows", test))]
fn next_service_step(
    look: ServiceLook,
    running_for: Duration,
    starts: u32,
    elapsed: Duration,
) -> ServiceStep {
    let spent = elapsed >= SERVICE_SETTLE_BUDGET;
    match look {
        ServiceLook::Missing | ServiceLook::Marked => {
            ServiceStep::Done(ServiceVerdict::NotInstalled)
        }
        ServiceLook::Unreadable => ServiceStep::Done(ServiceVerdict::Unreadable),
        ServiceLook::Running if running_for >= SERVICE_STABLE_FOR => {
            ServiceStep::Done(ServiceVerdict::Running)
        }
        ServiceLook::Running if spent => ServiceStep::Done(ServiceVerdict::RunningBriefly),
        ServiceLook::Running => ServiceStep::Wait,
        ServiceLook::Stopped if spent || starts >= MAX_SERVICE_STARTS => {
            ServiceStep::Done(ServiceVerdict::Stopped)
        }
        ServiceLook::Stopped => ServiceStep::Start,
        ServiceLook::StartPending | ServiceLook::StopPending | ServiceLook::Paused if spent => {
            ServiceStep::Done(ServiceVerdict::Unsettled)
        }
        ServiceLook::StartPending | ServiceLook::StopPending | ServiceLook::Paused => {
            ServiceStep::Wait
        }
    }
}

/// What a refused start means. `None` = keep watching: 1056
/// (`ERROR_SERVICE_ALREADY_RUNNING`) says only that the SCM still holds an
/// instance — a running one, or a STOP_PENDING one, the read #2711's
/// one-shot check got wrong — so the next read decides; anything unknown is
/// explained by the next read as well.
#[cfg(any(target_os = "windows", test))]
fn start_refusal(code: u32) -> Option<ServiceVerdict> {
    match code {
        5 => Some(ServiceVerdict::Denied),
        1058 => Some(ServiceVerdict::Disabled),
        // ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE.
        1060 | 1072 => Some(ServiceVerdict::NotInstalled),
        _ => None,
    }
}

/// The watcher's hands on the service: the SCM in production, a script
/// in the tests.
#[cfg(any(target_os = "windows", test))]
trait ServiceHandle {
    fn look(&mut self) -> ServiceLook;
    /// `Err` carries the raw win32 code.
    fn start(&mut self) -> Result<(), u32>;
    /// #5196 — how long a start waits for an install that runs, all of them together:
    /// a second try that is still at work can be replacing the service's own files.
    fn start_waits(&self) -> Duration {
        Duration::ZERO
    }
    /// Whether Windows Installer runs an install on this machine.
    fn install_runs(&mut self) -> bool {
        false
    }
}

/// What the settle saw and did.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug)]
struct ServiceSettle {
    verdict: ServiceVerdict,
    starts: u32,
    /// Every read, in order, a run of equal reads kept once.
    seen: Vec<ServiceLook>,
    /// The last win32 code a start was refused with, if any.
    refused: Option<u32>,
}

#[cfg(any(target_os = "windows", test))]
impl ServiceSettle {
    /// The reads, e.g. `StopPending→Stopped→StartPending→Running`, at most
    /// [`Self::TRAIL_MAX`] of them (a flapping service is cut short).
    fn trail(&self) -> String {
        let mut parts: Vec<String> = self
            .seen
            .iter()
            .take(Self::TRAIL_MAX)
            .map(|l| format!("{l:?}"))
            .collect();
        if self.seen.len() > Self::TRAIL_MAX {
            parts.push(format!("…+{}", self.seen.len() - Self::TRAIL_MAX));
        }
        parts.join("→")
    }

    const TRAIL_MAX: usize = 12;

    /// The `last-install.json` note: the verdict, the starts it took, and the
    /// reads that led there.
    fn describe(&self) -> String {
        let mut s = format!(
            "{} ({} start{}; seen {}",
            self.verdict.words(),
            self.starts,
            if self.starts == 1 { "" } else { "s" },
            self.trail()
        );
        if let Some(code) = self.refused {
            s.push_str(&format!("; last start refused with {code}"));
        }
        s.push(')');
        s
    }
}

/// Watch the service until it is settled: RUNNING for
/// [`SERVICE_STABLE_FOR`], or a verdict the watcher cannot act past.
/// `elapsed` is the time since the watch began; `pause` sleeps.
///
/// #5196 — a stopped service is not started while an install runs, for at most
/// [`ServiceHandle::start_waits`]. That time is none of the budget's.
#[cfg(any(target_os = "windows", test))]
fn settle_service(
    name: &str,
    svc: &mut impl ServiceHandle,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> ServiceSettle {
    let mut starts = 0;
    let mut seen: Vec<ServiceLook> = Vec::new();
    let mut refused = None;
    let mut running_since: Option<Duration> = None;
    let mut waited = Duration::ZERO;
    loop {
        let from = elapsed();
        let now = from.saturating_sub(waited);
        let look = svc.look();
        if seen.last() != Some(&look) {
            seen.push(look);
            tracing::info!(service = name, state = ?look, at_ms = now.as_millis() as u64, "post-install service watch");
        }
        running_since = match look {
            ServiceLook::Running => running_since.or(Some(now)),
            _ => None,
        };
        let running_for = running_since.map_or(Duration::ZERO, |since| now.saturating_sub(since));
        match next_service_step(look, running_for, starts, now) {
            ServiceStep::Done(verdict) => {
                return ServiceSettle {
                    verdict,
                    starts,
                    seen,
                    refused,
                };
            }
            ServiceStep::Wait => {}
            ServiceStep::Start if waited < svc.start_waits() && svc.install_runs() => {
                if waited.is_zero() {
                    tracing::info!(
                        service = name,
                        "post-install: the service is STOPPED and an install runs; it is started once that is over"
                    );
                }
                pause(SERVICE_POLL);
                waited += elapsed().saturating_sub(from);
                continue;
            }
            ServiceStep::Start => {
                starts += 1;
                tracing::warn!(
                    service = name,
                    attempt = starts,
                    at_ms = now.as_millis() as u64,
                    "post-install: the service is STOPPED after the install — starting it"
                );
                if let Err(code) = svc.start() {
                    tracing::warn!(service = name, code, "post-install: service start refused");
                    refused = Some(code);
                    if let Some(verdict) = start_refusal(code) {
                        return ServiceSettle {
                            verdict,
                            starts,
                            seen,
                            refused,
                        };
                    }
                }
            }
        }
        pause(SERVICE_POLL);
    }
}

/// The SCM, through the `windows-service` crate. The state is read with
/// QUERY_STATUS alone, so a context that may not START the service still
/// reports what it saw.
#[cfg(target_os = "windows")]
struct ScmService {
    name: &'static str,
}

#[cfg(target_os = "windows")]
impl ServiceHandle for ScmService {
    fn look(&mut self) -> ServiceLook {
        use windows_service::service::{ServiceAccess, ServiceState};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let Ok(manager) =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        else {
            return ServiceLook::Unreadable;
        };
        let service = match manager.open_service(self.name, ServiceAccess::QUERY_STATUS) {
            Ok(s) => s,
            // ERROR_SERVICE_DOES_NOT_EXIST.
            Err(e) if win32_code(&e) == Some(1060) => return ServiceLook::Missing,
            // ERROR_SERVICE_MARKED_FOR_DELETE.
            Err(e) if win32_code(&e) == Some(1072) => return ServiceLook::Marked,
            Err(_) => return ServiceLook::Unreadable,
        };
        match service.query_status() {
            Ok(status) => match status.current_state {
                // #5098 — the SCM opens an entry an earlier delete marked, and
                // reports the state its host is in (`lifecycle::Scm::open`). Asked
                // only of one that is stopping or stopped, which is what a delete
                // that waited for the stop leaves; a context that may not ask (it
                // needs CHANGE_CONFIG) keeps the state it read. A host that did not
                // stop in time is deleted all the same
                // (`lifecycle::Retired::DeletedWhileRunning`) and reads Running
                // until it exits. Not asked there: a healthy update reads Running
                // every half second, and asking is a change that changes nothing.
                ServiceState::Stopped | ServiceState::StopPending
                    if crate::win_service::marked_for_delete(self.name) == Some(true) =>
                {
                    ServiceLook::Marked
                }
                ServiceState::Running => ServiceLook::Running,
                ServiceState::Stopped => ServiceLook::Stopped,
                ServiceState::StartPending => ServiceLook::StartPending,
                ServiceState::StopPending => ServiceLook::StopPending,
                ServiceState::Paused
                | ServiceState::PausePending
                | ServiceState::ContinuePending => ServiceLook::Paused,
            },
            Err(_) => ServiceLook::Unreadable,
        }
    }

    fn start(&mut self) -> Result<(), u32> {
        use windows_service::service::ServiceAccess;
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        // u32::MAX: a failure that carried no win32 code — unknown, so the
        // next read decides (`start_refusal` maps it to "keep watching").
        let code = |e: windows_service::Error| win32_code(&e).unwrap_or(u32::MAX);
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(code)?;
        let service = manager
            .open_service(self.name, ServiceAccess::START)
            .map_err(code)?;
        service.start::<&str>(&[]).map_err(code)
    }
}

#[cfg(target_os = "windows")]
fn win32_code(e: &windows_service::Error) -> Option<u32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error().map(|c| c as u32),
        _ => None,
    }
}

// RETIRED-NAME-ANCHOR(4): same pre-P4b folder — the watcher must run from
// the directory being vacated, which still carries the retired name.
/// P4b folder-rename fallback: probe the daemon at the RENAMED
/// install directory for this flavour
/// (`…\Roomler\roomlerd.exe`) when the own-path probe couldn't
/// verify the expected version. On the rename-hop upgrade the
/// watcher runs from the vacated `roomler-agent\` directory, so its
/// own path never sees the freshly-installed binary. Record-only,
/// like the rest of the watcher: a version match here upgrades the
/// outcome to `SucceededVerified` with a rename-aware note; anything
/// else leaves the own-path verdict untouched.
#[cfg(target_os = "windows")]
fn try_renamed_dir_fallback(
    outcome: &mut InstallOutcome,
    expected_version: &str,
    own: Option<&std::path::Path>,
    renamed: Option<&std::path::Path>,
) {
    let Some(candidate) = renamed else {
        return;
    };
    if Some(candidate) == own || !candidate.is_file() {
        return;
    }
    if let Ok(version) = version_said_by(candidate)
        && version_matches(&version, expected_version)
    {
        outcome.new_binary_path = Some(candidate.display().to_string());
        outcome.new_binary_version = Some(version.clone());
        outcome.status = InstallStatus::SucceededVerified;
        outcome.note = format!(
            "new binary verified at renamed install dir {} ({version}); watcher ran from the pre-rename path",
            candidate.display()
        );
    }
}

/// The daemon EXE path inside the post-P4b (`Roomler\`) install dir
/// for the given flavour. Split out of [`try_renamed_dir_fallback`]
/// so the pure path derivation is unit-testable without shelling
/// anything. The flavour comes from [`install_flavour`] — origin-
/// aware, so a staged-copy watcher still probes the right root.
#[cfg(target_os = "windows")]
fn renamed_daemon_candidate(flavour: crate::updater::WindowsInstallFlavour) -> Option<PathBuf> {
    crate::updater::install_dir_with_name(flavour, crate::updater::INSTALL_FOLDER_NAME)
        .map(|dir| dir.join("roomlerd.exe"))
}

/// Whether a `--version` line (e.g. "roomlerd 0.1.50") contains
/// the version triple from `expected_tag` (e.g. "agent-v0.1.50").
/// Tolerant on the prefix so we don't have to track release-tool
/// formatting changes.
pub(crate) fn version_matches(version_output: &str, expected_tag: &str) -> bool {
    let Some(triple) = crate::updater::parse_version(expected_tag) else {
        return false;
    };
    let needle = format!("{}.{}.{}", triple.0, triple.1, triple.2);
    version_output.contains(&needle)
}

/// #2724 — what `roomlerd self-update` does about a daemon running BESIDE it,
/// once its own install has completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BesideDaemon {
    /// The installed binary answers as the release it was installed as: ask
    /// the daemon to restart onto it.
    Restart,
    /// Leave the daemon on the image it runs, for this reason.
    Leave(String),
}

/// #2724 — decide [`BesideDaemon`] from the installed binary's `--version`
/// answer (`None`: it did not answer). Only a binary that answers as the
/// release just installed is restarted onto, P2b's rule for the same question
/// (`replaced_binary.rs`): a file that cannot run would take the daemon down
/// with it.
pub fn beside_daemon_after_install(version_answer: Option<&str>, latest: &str) -> BesideDaemon {
    match version_answer.map(str::trim) {
        Some(answer) if version_matches(answer, latest) => BesideDaemon::Restart,
        Some(answer) => BesideDaemon::Leave(format!(
            "the installed binary answers {answer:?}, not {latest}"
        )),
        None => BesideDaemon::Leave("the installed binary did not answer --version".to_string()),
    }
}

/// #3340 — whether an installer's exit code means the install went through.
/// `msiexec` says 3010 (`ERROR_SUCCESS_REBOOT_REQUIRED`) when it replaced a file in
/// use, and 1641 (`ERROR_SUCCESS_REBOOT_INITIATED`) belongs to the same family. The
/// version on disk still decides the verdict.
fn installer_went_through(code: i32) -> bool {
    matches!(code, 0 | 3010 | 1641)
}

/// #3340 — say so when the installer went through and asked for a reboot.
fn note_reboot_asked(outcome: &mut InstallOutcome, code: i32) {
    if code != 0 {
        outcome.note = format!(
            "{}; installer exit {code}: a reboot was asked for",
            outcome.note
        );
    }
}

/// #3302 — the verdict when the installer was gone before anyone could read how it
/// ended, after [`verify_new_binary`] has looked at the disk. A refused MSI is over
/// in under a second and the watcher starts after it, so the expected version not
/// being there is a failed install, not a success nobody could confirm.
fn verdict_with_no_exit_code(outcome: &mut InstallOutcome) {
    outcome.installer_exit_code = None;
    if outcome.status == InstallStatus::SucceededVerified {
        outcome.note = format!(
            "{}; the installer was gone before its exit could be read",
            outcome.note
        );
    } else {
        outcome.status = InstallStatus::InstallerFailed;
        outcome.note = format!(
            "the installer was gone before its exit could be read, and {}",
            outcome.note
        );
    }
}

/// How long before a record that is older than its watcher can be is looked at again,
/// while an install runs.
const WHILE_ONE_RUNS: Duration = Duration::from_secs(5 * 60);

/// What [`settle_unreported`] did with a record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Settle {
    /// It has a verdict already.
    HasVerdict,
    /// It now has one: write it back.
    Settled,
    /// A watcher could still be at work on it, for this long.
    TooSoon(Duration),
}

/// #3302 — give a record still at `InProgress` the verdict its watcher never wrote.
/// Called by a daemon that has reached the clean-run threshold, so no installer is
/// about to replace it and a live watcher has had its chance. A watcher that does
/// come back later overwrites this with what it knows.
///
/// The daemon being the expected version settles it at any age. Anything else waits
/// out [`WATCHER_LIFETIME`], and then says plainly that nobody will ever say more.
/// But not while an install runs (`install_runs`, asked only then): the watcher counts
/// the time the computer was awake, this age does not, so a lid that was closed during a
/// slow install makes the record older than its watcher (#5379).
///
/// #4302 — a note the watcher wrote stays first, and the settle's words follow it:
/// a wedge it was recovering from, or a console control event that stopped it.
pub(crate) fn settle_unreported(
    outcome: &mut InstallOutcome,
    running_version: &str,
    now_unix: u64,
    install_runs: impl FnOnce() -> bool,
) -> Settle {
    if outcome.status != InstallStatus::InProgress {
        return Settle::HasVerdict;
    }
    let settled = if version_matches(running_version, &outcome.expected_version) {
        outcome.status = InstallStatus::SucceededVerified;
        outcome.new_binary_version = Some(format!("roomlerd {running_version}"));
        format!(
            "the watcher left no verdict; this daemon is {running_version}, and has stayed up on it"
        )
    } else {
        let age = now_unix.saturating_sub(outcome.started_unix);
        let life = WATCHER_LIFETIME.as_secs();
        if age < life {
            return Settle::TooSoon(Duration::from_secs(life - age));
        }
        if install_runs() {
            return Settle::TooSoon(WHILE_ONE_RUNS);
        }
        outcome.status = InstallStatus::WatcherStopped;
        format!(
            "no verdict after {} min: the watcher was stopped first. This daemon is \
             {running_version}, and the install was for {}",
            age / 60,
            outcome.expected_version
        )
    };
    outcome.note = with_note(&outcome.note, &settled);
    if let Some(watcher) = &outcome.watcher {
        outcome.note = with_note(&outcome.note, &watcher_words(watcher));
    }
    outcome.finished_unix = Some(now_unix);
    Settle::Settled
}

/// #4302 — what a settled record says of the watcher that left it: the files of
/// the install folder it held when it began.
fn watcher_words(watcher: &InstallWatcher) -> String {
    if watcher.held.is_empty() {
        format!(
            "the watcher (pid {}) held no file in the install folder when it began",
            watcher.pid
        )
    } else {
        format!(
            "the watcher (pid {}) held these files in the install folder when it began: {}",
            watcher.pid,
            watcher.held.join(", ")
        )
    }
}

/// #3302 — [`settle_unreported`] on the record on disk. Returns how long to wait
/// before looking again, when a watcher could still be at work on it.
pub fn settle_record(running_version: &str) -> Option<Again> {
    settle_record_in(
        &outcome_paths(),
        running_version,
        unix_now(),
        failed_lately::installer_runs,
    )
}

/// When a record that [`settle_record`] left as it was is looked at again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    /// It is too young to be settled for this long, or its install can be at work.
    After(Duration),
    /// Another program has it open.
    OnceFree,
}

/// How long before a record that another program had open is looked at again: each look
/// that finds it so doubles the pause, up to the longest.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
const LOOK_AGAIN_MOST: Duration = Duration::from_secs(60 * 60);

/// Goes on with a settle until the record needs none: `first` is what
/// [`settle_record`] answered, and `look` asks it again. A record that stays in use is
/// never given up, for nothing else in this daemon's life settles it.
pub async fn until_settled(first: Option<Again>, mut look: impl FnMut() -> Option<Again>) {
    let (mut next, mut pause, mut said) = (first, LOOK_AGAIN, false);
    while let Some(again) = next {
        let wait = match again {
            Again::After(wait) => wait,
            Again::OnceFree => {
                if !std::mem::replace(&mut said, true) {
                    tracing::warn!(
                        "another program has the install record open: it is not settled now, and \
                         is looked at again until it is free"
                    );
                }
                let longer = (pause * 2).min(LOOK_AGAIN_MOST);
                std::mem::replace(&mut pause, longer)
            }
        };
        tokio::time::sleep(wait).await;
        next = look();
    }
}

/// [`settle_record`] over given files, at a given time.
fn settle_record_in(
    paths: &[PathBuf],
    running_version: &str,
    now_unix: u64,
    install_runs: impl FnOnce() -> bool,
) -> Option<Again> {
    let (path, mut outcome) = match read_newest_outcome(paths) {
        Ok(Some(found)) => found,
        Ok(None) => return None,
        Err(e) if is_in_use(&e) => return Some(Again::OnceFree),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "could not read the install record");
            return None;
        }
    };
    match settle_unreported(&mut outcome, running_version, now_unix, install_runs) {
        Settle::HasVerdict => None,
        Settle::TooSoon(wait) => Some(Again::After(wait)),
        Settle::Settled => {
            match write_outcome_at(&path, &outcome) {
                Ok(_) => tracing::warn!(
                    status = ?outcome.status,
                    expected = %outcome.expected_version,
                    "the install's watcher left no verdict; settled its record"
                ),
                Err(e) if is_in_use(&e) => return Some(Again::OnceFree),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "could not settle the install record")
                }
            }
            None
        }
    }
}

#[derive(Debug)]
enum WaitOutcome {
    Exited(i32),
    /// #3302 — gone before this watcher looked, so nobody read how it ended. Windows
    /// only: `wait_pid_unix` is never the installer's parent, reads no exit at all,
    /// and keeps its stand-in 0.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    AlreadyGone,
    Timeout,
    // Constructed only in `wait_pid_windows` and the
    // non-windows-non-unix fallback; the unix wait path
    // never produces an error today.
    #[allow(dead_code)]
    Error(anyhow::Error),
}

fn wait_for_pid(pid: u32, budget: Duration) -> WaitOutcome {
    #[cfg(target_os = "windows")]
    {
        wait_pid_windows(pid, budget)
    }
    #[cfg(all(unix, not(target_os = "windows")))]
    {
        wait_pid_unix(pid, budget)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = (pid, budget);
        WaitOutcome::Error(anyhow::anyhow!("unsupported platform"))
    }
}

#[cfg(target_os = "windows")]
fn wait_pid_windows(pid: u32, budget: Duration) -> WaitOutcome {
    type Handle = *mut std::ffi::c_void;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    // ERROR_INVALID_PARAMETER fires when OpenProcess is called for
    // a pid that doesn't exist (already exited or never existed).
    const ERROR_INVALID_PARAMETER: u32 = 87;

    unsafe extern "system" {
        fn OpenProcess(desired: u32, inherit: i32, pid: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        fn GetExitCodeProcess(handle: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetLastError() -> u32;
    }

    // SAFETY: OpenProcess returns NULL on error and a valid handle
    // otherwise. We CloseHandle in every branch.
    let h = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return WaitOutcome::AlreadyGone;
        }
        return WaitOutcome::Error(anyhow::anyhow!("OpenProcess({pid}) failed (err {err})"));
    }
    let result = unsafe { WaitForSingleObject(h, budget.as_millis() as u32) };
    let outcome = if result == WAIT_OBJECT_0 {
        let mut code: u32 = 0;
        // SAFETY: handle is valid and we own the out-pointer.
        let ok = unsafe { GetExitCodeProcess(h, &mut code) };
        if ok != 0 {
            WaitOutcome::Exited(code as i32)
        } else {
            WaitOutcome::Error(anyhow::anyhow!(
                "GetExitCodeProcess failed (err {})",
                unsafe { GetLastError() }
            ))
        }
    } else if result == WAIT_TIMEOUT {
        WaitOutcome::Timeout
    } else {
        WaitOutcome::Error(anyhow::anyhow!(
            "WaitForSingleObject returned {result} (err {})",
            unsafe { GetLastError() }
        ))
    };
    // SAFETY: closing our owned handle.
    unsafe {
        CloseHandle(h);
    }
    outcome
}

#[cfg(all(unix, not(target_os = "windows")))]
fn wait_pid_unix(pid: u32, budget: Duration) -> WaitOutcome {
    let pid_i = pid as libc::pid_t;
    let start = Instant::now();
    while start.elapsed() < budget {
        // SAFETY: kill(pid, 0) is the canonical "does this process
        // exist" probe — sends signal 0 (does nothing) but does
        // permission + existence checks.
        let r = unsafe { libc::kill(pid_i, 0) };
        if r != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::ESRCH {
                // Process is gone. We can't recover the exit code
                // because we weren't the parent (waitpid would need
                // to be); return Exited(0) and let the version check
                // be the source of truth on whether the install
                // actually worked.
                return WaitOutcome::Exited(0);
            }
            // EPERM means the process exists but we can't signal it.
            // Keep polling — we'll see ESRCH when it actually exits.
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    WaitOutcome::Timeout
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// FR-67 P3 — the read half. Everything above writes `last-install.json`;
// nothing read it until this, on any platform: `read_outcome` had no caller
// (the module doc's "the new binary reads it at startup" was never wired),
// so the only hosts anyone looked at were the ones somebody SSHed into.
// ---------------------------------------------------------------------------

impl InstallStatus {
    /// The status word as the wire and the CLI spell it — the SAME spelling
    /// the file carries and the watcher's `post-install verdict:` line prints,
    /// so one grep finds all three surfaces. Locked to the serde spelling by
    /// `install_status_words_match_the_file_spelling`.
    pub fn word(&self) -> &'static str {
        match self {
            InstallStatus::InProgress => LastInstallStatus::IN_PROGRESS,
            InstallStatus::SucceededVerified => LastInstallStatus::SUCCEEDED_VERIFIED,
            InstallStatus::SucceededUnverified => LastInstallStatus::SUCCEEDED_UNVERIFIED,
            InstallStatus::InstallerFailed => LastInstallStatus::INSTALLER_FAILED,
            InstallStatus::Timeout => LastInstallStatus::TIMEOUT,
            InstallStatus::WatcherStopped => LastInstallStatus::WATCHER_STOPPED,
        }
    }
}

/// The record as this daemon reports it — in `roomler status`, in the
/// startup log, and (P5) in its hello. Read fresh from disk every time: on
/// Windows the new service starts while the watcher is still waiting on
/// msiexec, so the verdict lands AFTER this process began and a one-time
/// snapshot would show `InProgress` for the daemon's whole life.
///
/// ⚠️ A SystemContext worker logs to `service-logs`, and the watcher it spawns
/// writes into SYSTEM's profile, so the reader looks in both
/// ([`outcome_paths`], #3302) and `path` names the file the record came from,
/// or, with none, the first place it looked.
pub fn last_install_status() -> LastInstallStatus {
    static LAST: std::sync::Mutex<Option<LastInstallStatus>> = std::sync::Mutex::new(None);
    status_or_last(&outcome_paths(), &LAST)
}

/// What the record says, or `last`, what it said before, while another program
/// has it open.
fn status_or_last(
    paths: &[PathBuf],
    last: &std::sync::Mutex<Option<LastInstallStatus>>,
) -> LastInstallStatus {
    let (read, path) = read_for_status(paths);
    let in_use = read.as_ref().is_err_and(is_in_use);
    let mut last = last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &*last {
        Some(said) if in_use => said.clone(),
        _ => {
            let says = summarize(read, path.as_deref());
            if !in_use {
                *last = Some(says.clone());
            }
            says
        }
    }
}

/// [`last_install_status`] over given record files.
#[cfg(test)]
fn last_install_status_in(paths: &[PathBuf]) -> LastInstallStatus {
    let (read, path) = read_for_status(paths);
    summarize(read, path.as_deref())
}

/// The newest record among `paths` and its file; with none, the first place
/// looked at.
fn read_for_status(paths: &[PathBuf]) -> (Result<Option<InstallOutcome>>, Option<PathBuf>) {
    let path = newest_record_path(paths).or_else(|| paths.first().cloned());
    let read = match &path {
        Some(p) if p.exists() => read_outcome_at(p).map(Some),
        _ => Ok(None),
    };
    (read, path)
}

/// Pure half of [`last_install_status`]: one word from what the read
/// returned, every field of the record carried along.
///
/// ⚠️ `Absent` and `InProgress` are DIFFERENT words on purpose. "No install
/// has ever been recorded here" and "an install was recorded and its verdict
/// never came" lead to opposite next actions, and the second is the exact
/// state this FR was opened on (`last-install.json` frozen at `InProgress`
/// for `agent-v0.4.16` on a host running 0.4.50). Folding them into one
/// "nothing to show" would hide that bug one layer up from where it was found.
pub(crate) fn summarize(
    read: Result<Option<InstallOutcome>>,
    path: Option<&std::path::Path>,
) -> LastInstallStatus {
    let path = path.map(|p| p.display().to_string());
    let empty = |status: &str| LastInstallStatus {
        status: status.to_string(),
        expected_version: None,
        new_binary_version: None,
        started_unix: None,
        finished_unix: None,
        installer_exit_code: None,
        note: None,
        path: path.clone(),
        daemon: None,
    };
    match read {
        Ok(None) => empty(LastInstallStatus::ABSENT),
        Ok(Some(o)) => LastInstallStatus {
            status: o.status.word().to_string(),
            expected_version: Some(o.expected_version),
            new_binary_version: o.new_binary_version,
            started_unix: Some(o.started_unix),
            finished_unix: o.finished_unix,
            installer_exit_code: o.installer_exit_code,
            note: (!o.note.is_empty()).then_some(o.note),
            path,
            daemon: o.daemon,
        },
        Err(e) => LastInstallStatus {
            // The chain, not just the outermost context: a context-less
            // one-liner is how 21 consecutive watcher spawn failures read as
            // noise for months (P2).
            note: Some(format!("{e:#}")),
            ..empty(LastInstallStatus::UNREADABLE)
        },
    }
}

/// The level a startup line about `li` belongs at. INFO is the two quiet
/// states — a verified success and no record at all — plus a watcher that
/// can still be at work; everything else is a WARN that wants a look,
/// including the record this FR was opened on.
pub(crate) fn startup_level(li: &LastInstallStatus, now_unix: u64) -> tracing::Level {
    match li.status.as_str() {
        s if s == LastInstallStatus::SUCCEEDED_VERIFIED || s == LastInstallStatus::ABSENT => {
            tracing::Level::INFO
        }
        s if s == LastInstallStatus::IN_PROGRESS && !li.never_reported(now_unix) => {
            tracing::Level::INFO
        }
        _ => tracing::Level::WARN,
    }
}

/// Say at startup what the last install came to — one line, always prefixed
/// `last install:`, so `journalctl -g "last install"` / `roomler logs --grep`
/// finds it whatever the verdict. The words of [`LastInstallStatus`] each
/// get their own sentence; the level is [`startup_level`]'s.
pub fn log_at_startup() {
    let li = last_install_status();
    let now = unix_now();
    let age_s = li.started_unix.map(|s| now.saturating_sub(s));
    let status = li.status.as_str();
    let expected = li.expected_version.as_deref().unwrap_or("-");
    let note = li.note.as_deref().unwrap_or("");
    let path = li.path.as_deref().unwrap_or("(no log dir)");
    if startup_level(&li, now) == tracing::Level::INFO {
        match status {
            s if s == LastInstallStatus::ABSENT => tracing::info!(
                path,
                "last install: no record — no update has left one here yet"
            ),
            s if s == LastInstallStatus::IN_PROGRESS => tracing::info!(
                expected,
                age_s,
                "last install: in progress — the post-install watcher is still at work"
            ),
            _ => tracing::info!(
                expected,
                age_s,
                version = li.new_binary_version.as_deref().unwrap_or("-"),
                "last install: SucceededVerified"
            ),
        }
    } else {
        match status {
            s if s == LastInstallStatus::IN_PROGRESS => tracing::warn!(
                expected,
                age_s,
                path,
                "last install: NEVER REPORTED — the watcher wrote InProgress and no verdict followed; it was killed before it could write one (FR-67)"
            ),
            s if s == LastInstallStatus::UNREADABLE => {
                tracing::warn!(path, error = note, "last install: record UNREADABLE")
            }
            _ => tracing::warn!(
                status,
                expected,
                age_s,
                exit = ?li.installer_exit_code,
                note,
                "last install: not a verified success — needs a look"
            ),
        }
    }
    // FR-150 P1b — and what the watcher found of the daemon after it.
    if let Some(d) = &li.daemon {
        let rungs = d.rungs.join("; ");
        if d.running {
            tracing::info!(
                how = d.how.as_deref().unwrap_or("-"),
                rungs,
                "last install: the daemon was back when the watcher finished"
            );
        } else {
            tracing::warn!(
                rungs,
                "last install: the watcher left NO daemon running; this one was started later (FR-150)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #4302 — the wedge recovery runs `taskkill` by its full path from the
    /// system folder, like the daemon's other system tools (FR-129).
    #[cfg(target_os = "windows")]
    #[test]
    fn recovery_runs_taskkill_from_the_system_folder() {
        let program = recovery_program("taskkill.exe");
        assert!(program.is_absolute(), "{}", program.display());
        assert_eq!(program, crate::appdirs::system32_tool("taskkill.exe"));
        assert!(program.is_file(), "no taskkill at {}", program.display());
    }

    /// #3302 — a process gone before the wait began has no exit code anyone read.
    /// A 0 here made a refused MSI read as a success: the record said exit 0 and the
    /// MSI's own log said 1603.
    ///
    /// A pid no process can hold, not a child that has exited: anything else on the
    /// host with a handle to that child (a CI runner did) keeps its process object
    /// there to ask, and the wait then reads its true code, the next test's case.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_process_gone_before_the_wait_has_no_exit_code() {
        let out = wait_for_pid(0x7FFF_FFFC, Duration::from_secs(1));
        assert!(matches!(out, WaitOutcome::AlreadyGone), "{out:?}");
    }

    /// The other side of it: a process the wait did catch reports what it said.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_process_the_wait_caught_reports_its_exit_code() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit 1603"])
            .spawn()
            .expect("spawn cmd");
        // `child` keeps its handle open, so the process object is there to ask.
        let out = wait_for_pid(child.id(), Duration::from_secs(20));
        child.wait().expect("wait");
        assert!(matches!(out, WaitOutcome::Exited(1603)), "{out:?}");
    }

    /// #5125 — which verdicts the record of the held release takes: two runs that ended
    /// 1603 hold the release, no other end counts, and an install that went through
    /// clears it, one that waits for the next boot (3010) too.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_verdicts_that_hold_a_release_back() {
        use crate::held_release::{Store, held};
        let latest = "agent-v99.0.1";
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let mut started = 1_795_000_000;
        let mut verdict = |code: Option<i32>, status, wedged_twice| {
            started += 100;
            let outcome = InstallOutcome {
                installer_exit_code: code,
                status,
                ..unreported(latest, started)
            };
            tell_the_held_release(&store, &outcome, wedged_twice);
            let records = store.records();
            (
                records.first().map_or(0, |r| r.tries),
                held(&records, latest, env!("CARGO_PKG_VERSION")).is_some(),
            )
        };
        let failed = InstallStatus::InstallerFailed;
        assert_eq!(verdict(Some(1618), failed.clone(), false), (0, false));
        assert_eq!(verdict(Some(1602), failed.clone(), false), (0, false));
        assert_eq!(verdict(Some(1603), failed.clone(), false), (1, false));
        // Between two tries: another installer, an end nobody read, one wedge, a
        // watcher that was stopped.
        for (code, status) in [
            (Some(1618), failed.clone()),
            (None, InstallStatus::SucceededUnverified),
            (None, InstallStatus::Timeout),
            (None, InstallStatus::WatcherStopped),
        ] {
            assert_eq!(
                verdict(code, status.clone(), false),
                (1, false),
                "{status:?}"
            );
        }
        assert_eq!(verdict(Some(1603), failed.clone(), false), (2, true));
        assert_eq!(verdict(Some(1618), failed.clone(), false), (2, true));
        assert_eq!(
            verdict(Some(3010), InstallStatus::SucceededUnverified, false),
            (0, false),
            "installed, with one file for the boot"
        );
        assert_eq!(verdict(None, InstallStatus::Timeout, true), (1, false));
        assert_eq!(verdict(None, InstallStatus::Timeout, true), (2, true));
        assert_eq!(
            verdict(Some(0), InstallStatus::SucceededVerified, false),
            (0, false)
        );
    }

    fn unreported(expected: &str, started_unix: u64) -> InstallOutcome {
        InstallOutcome {
            installer_pid: 42,
            installer_path: "x.msi".into(),
            expected_version: expected.into(),
            started_unix,
            finished_unix: None,
            installer_exit_code: None,
            new_binary_path: None,
            new_binary_version: None,
            status: InstallStatus::InProgress,
            note: String::new(),
            daemon: None,
            watcher: None,
            missing_service: None,
        }
    }

    /// #3302, the field record: a refused MSI, the old version still on disk. It
    /// read `SucceededUnverified` with an exit 0 nobody had read.
    #[test]
    fn an_installer_gone_with_the_old_version_on_disk_failed() {
        let mut o = unreported("agent-v0.4.196", 1000);
        o.status = InstallStatus::SucceededUnverified;
        o.note = "new binary reports roomlerd 0.4.197 but expected agent-v0.4.196".into();
        verdict_with_no_exit_code(&mut o);
        assert_eq!(o.status, InstallStatus::InstallerFailed);
        assert_eq!(o.installer_exit_code, None);
        assert!(o.note.contains("gone before its exit could be read"));
        assert!(o.note.contains("reports roomlerd 0.4.197"), "{}", o.note);
    }

    #[test]
    fn an_installer_gone_with_the_new_version_on_disk_succeeded() {
        let mut o = unreported("agent-v0.4.197", 1000);
        o.status = InstallStatus::SucceededVerified;
        o.note = "new binary reports roomlerd 0.4.197".into();
        verdict_with_no_exit_code(&mut o);
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert_eq!(o.installer_exit_code, None);
        assert!(o.note.contains("gone before its exit could be read"));
    }

    /// #3340 — 3010 is a success that wants a reboot, measured on a self-update whose
    /// row was online on the new version 15 s later, and on the record as a failure.
    #[test]
    fn a_reboot_asked_for_is_no_failed_install() {
        for code in [0, 3010, 1641] {
            assert!(installer_went_through(code), "{code}");
        }
        for code in [1, -1, 1602, 1603, 1618, 1625] {
            assert!(!installer_went_through(code), "{code}");
        }
    }

    #[test]
    fn the_note_says_a_reboot_was_asked_for_and_only_then() {
        let mut o = unreported("agent-v0.4.197", 1000);
        o.note = "new binary reports roomlerd 0.4.197".into();
        note_reboot_asked(&mut o, 0);
        assert_eq!(o.note, "new binary reports roomlerd 0.4.197");
        note_reboot_asked(&mut o, 3010);
        assert!(o.note.contains("3010"), "{}", o.note);
        assert!(o.note.contains("reboot"), "{}", o.note);
    }

    #[test]
    fn a_daemon_on_the_expected_version_settles_the_record_at_any_age() {
        let mut o = unreported("agent-v0.4.197", 1000);
        assert_eq!(
            settle_unreported(&mut o, "0.4.197", 1010, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert_eq!(o.finished_unix, Some(1010));
        assert_eq!(o.new_binary_version.as_deref(), Some("roomlerd 0.4.197"));
        assert_eq!(o.installer_exit_code, None, "nobody read it");
        assert!(o.note.contains("no verdict"), "{}", o.note);
    }

    #[test]
    fn another_version_waits_out_the_watchers_life_before_it_says_so() {
        let life = WATCHER_LIFETIME.as_secs();
        let mut o = unreported("agent-v0.4.198", 1000);
        assert_eq!(
            settle_unreported(&mut o, "0.4.197", 1000 + life - 60, || false),
            Settle::TooSoon(Duration::from_secs(60))
        );
        assert_eq!(o.status, InstallStatus::InProgress);
        assert_eq!(o.finished_unix, None);

        assert_eq!(
            settle_unreported(&mut o, "0.4.197", 1000 + life, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::WatcherStopped);
        assert_eq!(o.finished_unix, Some(1000 + life));
        assert!(o.note.contains("0.4.197"), "{}", o.note);
        assert!(o.note.contains("agent-v0.4.198"), "{}", o.note);
    }

    /// #5379 — the watcher counts the time the computer was awake, and the record's age
    /// does not: with a lid closed for hours in the middle of a slow install the record is
    /// older than its watcher, which is at work. Given up then, it would say that no
    /// install of ours runs, and the next check would start another one beside it.
    #[test]
    fn a_record_past_its_watchers_life_waits_while_an_install_runs() {
        let life = WATCHER_LIFETIME.as_secs();
        for now in [1000 + life, 1000 + 9 * life] {
            let mut o = unreported("agent-v0.4.198", 1000);
            assert_eq!(
                settle_unreported(&mut o, "0.4.197", now, || true),
                Settle::TooSoon(WHILE_ONE_RUNS)
            );
            assert_eq!(o, unreported("agent-v0.4.198", 1000));
        }
        // Nobody is asked where the answer does not depend on it.
        let not_asked = || -> bool { panic!("asked") };
        let mut o = unreported("agent-v0.4.198", 1000);
        assert_eq!(
            settle_unreported(&mut o, "0.4.197", 1000 + life - 1, not_asked),
            Settle::TooSoon(Duration::from_secs(1))
        );
        assert_eq!(
            settle_unreported(&mut o, "0.4.198", 1000 + life, not_asked),
            Settle::Settled
        );

        // On the disk: it is looked at again some minutes later, and is as it was. With
        // no install at work any more it gets its verdict.
        let dir = tempfile::tempdir().unwrap();
        let paths = record_paths_in(Some(dir.path().to_path_buf()), None);
        write_outcome_at(&paths[0], &unreported("agent-v0.4.198", 1000)).unwrap();
        let settle = |runs: bool| settle_record_in(&paths, "0.4.197", 1000 + life, || runs);
        assert_eq!(settle(true), Some(Again::After(WHILE_ONE_RUNS)));
        let status = || read_outcome_at(&paths[0]).unwrap().status;
        assert_eq!(status(), InstallStatus::InProgress);
        assert_eq!(settle(false), None);
        assert_eq!(status(), InstallStatus::WatcherStopped);
    }

    /// A clock stepped back must not settle a live watcher's record, and must not panic.
    #[test]
    fn a_start_in_the_future_reads_as_just_started() {
        let mut o = unreported("agent-v0.4.198", 5000);
        assert_eq!(
            settle_unreported(&mut o, "0.4.197", 1000, || false),
            Settle::TooSoon(WATCHER_LIFETIME)
        );
        assert_eq!(o.status, InstallStatus::InProgress);
    }

    /// A verdict is the watcher's to give: nothing here rewrites one, whatever the
    /// version and however old.
    #[test]
    fn a_record_with_a_verdict_is_left_alone() {
        for status in [
            InstallStatus::SucceededVerified,
            InstallStatus::SucceededUnverified,
            InstallStatus::InstallerFailed,
            InstallStatus::Timeout,
            InstallStatus::WatcherStopped,
        ] {
            let mut o = unreported("agent-v0.4.198", 0);
            o.status = status.clone();
            o.note = "the watcher's word".into();
            assert_eq!(
                settle_unreported(&mut o, "0.4.197", 99_999, || false),
                Settle::HasVerdict
            );
            assert_eq!(o.status, status);
            assert_eq!(o.note, "the watcher's word");
            assert_eq!(o.finished_unix, None);
        }
    }

    /// Give a file a last-write time, so which record is newer doesn't hang on the
    /// clock's resolution.
    fn written_at(path: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// #3302, the per-machine field read: a SystemContext worker logs to
    /// `service-logs`, its watcher into SYSTEM's profile, and the settle looked in
    /// its own dir only.
    #[test]
    fn a_record_is_looked_for_in_the_profile_too_and_each_dir_once() {
        let own = PathBuf::from(r"C:\ProgramData\roomler\roomler\service-logs");
        let profile = PathBuf::from(
            r"C:\Windows\System32\config\systemprofile\AppData\Local\roomler\roomler\data\logs",
        );
        let record = |d: &PathBuf| d.join("last-install.json");
        assert_eq!(
            record_paths_in(Some(own.clone()), Some(profile.clone())),
            vec![record(&own), record(&profile)]
        );
        assert_eq!(
            record_paths_in(Some(profile.clone()), Some(profile.clone())),
            vec![record(&profile)]
        );
        assert_eq!(
            record_paths_in(None, Some(profile.clone())),
            vec![record(&profile)]
        );
        assert!(record_paths_in(None, None).is_empty());
    }

    #[test]
    fn the_settle_finds_the_watchers_record_in_the_other_dir_and_leaves_it_there() {
        let own = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let paths = record_paths_in(
            Some(own.path().to_path_buf()),
            Some(profile.path().to_path_buf()),
        );
        write_outcome_at(&paths[1], &unreported("agent-v0.4.221", 1000)).unwrap();

        assert_eq!(settle_record_in(&paths, "0.4.221", 1400, || false), None);

        assert!(!paths[0].exists(), "nothing new in the worker's own dir");
        let (path, o) = read_newest_outcome(&paths).unwrap().unwrap();
        assert_eq!(path, paths[1]);
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert_eq!(o.finished_unix, Some(1400));
    }

    #[test]
    fn the_most_recently_written_record_is_the_one_read() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let paths = record_paths_in(Some(a.path().to_path_buf()), Some(b.path().to_path_buf()));
        write_outcome_at(&paths[0], &unreported("agent-v0.4.220", 1000)).unwrap();
        write_outcome_at(&paths[1], &unreported("agent-v0.4.221", 2000)).unwrap();
        written_at(&paths[0], 5_000);
        written_at(&paths[1], 6_000);
        let (path, o) = read_newest_outcome(&paths).unwrap().unwrap();
        assert_eq!(
            (path, o.expected_version.as_str()),
            (paths[1].clone(), "agent-v0.4.221")
        );

        written_at(&paths[0], 7_000);
        let (path, o) = read_newest_outcome(&paths).unwrap().unwrap();
        assert_eq!(
            (path, o.expected_version.as_str()),
            (paths[0].clone(), "agent-v0.4.220")
        );
    }

    #[test]
    fn an_unreadable_newest_record_is_not_hidden_by_an_older_one() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let paths = record_paths_in(Some(a.path().to_path_buf()), Some(b.path().to_path_buf()));
        write_outcome_at(&paths[0], &unreported("agent-v0.4.220", 1000)).unwrap();
        std::fs::write(&paths[1], "{ \"status\": \"InProg").unwrap();
        written_at(&paths[0], 5_000);
        written_at(&paths[1], 6_000);
        assert!(read_newest_outcome(&paths).is_err());
        assert_eq!(settle_record_in(&paths, "0.4.220", 9_000, || false), None);
        assert_eq!(
            std::fs::read_to_string(&paths[1]).unwrap(),
            "{ \"status\": \"InProg",
            "the settle writes nothing over a record it could not read"
        );
    }

    /// #5122 — a later check that leaves a held file alone says so in the record
    /// of the update that found it held, once, and in no other record.
    #[test]
    fn what_a_later_check_waits_for_goes_into_the_record_of_that_release() {
        let a = tempfile::tempdir().unwrap();
        let paths = record_paths_in(Some(a.path().to_path_buf()), None);
        assert!(!note_on_last_install_in(&paths, "agent-v0.4.255", "held"));
        let mut o = unreported("agent-v0.4.255", 1000);
        write_outcome_at(&paths[0], &o).unwrap();
        assert!(
            !note_on_last_install_in(&paths, "agent-v0.4.255", "held"),
            "a watcher can still be at work on it"
        );
        o.status = InstallStatus::SucceededUnverified;
        o.installer_exit_code = Some(3010);
        o.note = "reports 0.4.254".into();
        write_outcome_at(&paths[0], &o).unwrap();
        assert!(!note_on_last_install_in(&paths, "agent-v0.4.256", "held"));
        assert!(note_on_last_install_in(&paths, "agent-v0.4.255", "held"));
        assert!(!note_on_last_install_in(&paths, "agent-v0.4.255", "held"));
        let (_, after) = read_newest_outcome(&paths).unwrap().unwrap();
        assert_eq!(after.note, "reports 0.4.254; held");
        o.note = after.note.clone();
        assert_eq!(after, o, "nothing but the note");
    }

    #[test]
    fn no_record_anywhere_is_nothing_to_settle() {
        let a = tempfile::tempdir().unwrap();
        let paths = record_paths_in(Some(a.path().to_path_buf()), None);
        assert!(read_newest_outcome(&paths).unwrap().is_none());
        assert_eq!(settle_record_in(&paths, "0.4.221", 1000, || false), None);
        assert!(!paths[0].exists());
    }

    /// What the record holds its life by: the watcher's real budgets must fit in it.
    /// Its verdict is in the record before it looks at the service, so what it does
    /// for a service that is missing, or in the wrong mode, has a second one. Both
    /// together end before anybody takes the folder with the watcher's own copy for
    /// a leftover.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_watchers_life_covers_its_budgets() {
        // The version is asked for in one place, or in two (the renamed folder).
        let version = (HELD_WAIT + VERSION_BUDGET) * 2;
        // All of a stuck install's recovery, and two starts of `msiexec` in it. An
        // administrator's prompt, where there is one, has no limit of ours.
        let stuck = stuck_install::Limits::OF_AN_UPDATE.longest();
        assert_eq!(stuck, Duration::from_secs(6_690));
        let verdict = stuck + HELD_WAIT * 2 + LOG_ASKS * 3 + POST_INSTALL_SETTLE + version;
        // A stopped service waits for an install that runs (#5196).
        let quiet = missing_service::INSTALLER_QUIET_BUDGET;
        let budgets = verdict + quiet + SERVICE_SETTLE_BUDGET;
        assert_eq!(budgets, Duration::from_millis(7_133_500));
        assert!(budgets < WATCHER_LIFETIME, "{budgets:?}");

        // The way before (`ROOMLERD_WATCHER_ONLY_OURS=0`): between the two installs
        // `taskkill` twice, each with its pause, and the start of `msiexec`; and
        // `taskkill` for one that wedges again.
        let retry = (HELD_WAIT + RECOVERY_PAUSE) * 2 + LOG_ASKS * 3 + HELD_WAIT * 2;
        let before = INSTALLER_BUDGET * 2 + retry + POST_INSTALL_SETTLE + version;
        assert!(before < verdict, "{before:?}");

        let after = missing_service::longest_after_the_verdict();
        assert_eq!(after, Duration::from_secs(1812));
        assert!(after < WATCHER_LIFETIME, "{after:?}");
        let whole = verdict + after;
        assert!(whole < crate::updater::STALE_STAGING_DIR_AGE, "{whole:?}");

        // #5362 — on a per-user install, the process that began it, then each rung.
        // The installed binary and the launcher are asked for first; `schtasks` too,
        // for `no_wait::START_WAIT` a call, which this leaves out.
        let rungs = USER_DAEMON_RUNG_WAIT * 3 + USER_REGISTER_BUDGET + HELD_WAIT * 2;
        let after = starter::WAITED_FOR + rungs;
        assert!(after < WATCHER_LIFETIME, "{after:?}");
    }

    /// The limit `name` in `source`: the package's DLL and the launcher are programs
    /// of their own, so theirs are read where they stand.
    #[cfg(target_os = "windows")]
    fn limit_in(source: &str, name: &str) -> Duration {
        let value = source.split(&format!("const {name}: ")).nth(1);
        let secs = value
            .and_then(|value| value.split(';').next()?.split("from_secs(").nth(1))
            .and_then(|secs| secs.split(')').next()?.parse().ok());
        Duration::from_secs(secs.unwrap_or_else(|| panic!("{name} is not there")))
    }

    /// The per-Machine package's steps, each at its own limit, are over within the
    /// time that the watcher gives an update's installer. Every sum is exact, so a
    /// limit that changes shows here.
    ///
    /// ⚠️ These are the limits of our own steps alone. Windows Installer's own time,
    /// its look at the files and the copying, comes on top, so the room that is left
    /// is small: whoever adds a step or a second takes it from somewhere. Whoever needs
    /// room takes it from the two 120 s of the restart, and not from the 30 s.
    #[cfg(target_os = "windows")]
    #[test]
    fn an_updates_installer_has_the_time_for_its_steps() {
        use crate::win_service::lifecycle::STOP_WAIT_BOUND;
        let secs = Duration::from_secs;
        let wxs = include_str!("../wix-perMachine/main.wxs");
        let launcher = include_str!("../../roomlerdw/src/main.rs");
        let [asks, asks_longer] = ["ASKS_FOR", "THEY_ASK_FOR"].map(|name| limit_in(launcher, name));
        let dll = include_str!("../../roomler-msi-ca/src/stop_first.rs");
        let dll = |names: &[&str]| -> Duration { names.iter().map(|n| limit_in(dll, n)).sum() };

        // `StopServiceFirst`, then `StopServiceForUpgrade`: its launcher, the stop,
        // and the files that another program has open.
        let first = dll(&["LAUNCHER_BOUND", "AGAIN_BOUND", "STOP_BOUND", "START_BOUND"]);
        let stop = asks_longer + STOP_WAIT_BOUND + crate::held_files::LET_GO_BOUND;
        let old_files_go = first + stop;
        assert_eq!(old_files_go, secs(274));
        assert!(old_files_go * 2 <= INSTALLER_BUDGET);

        // `CleanupLegacyPerUser`, `RegisterService`, and one of the three SystemContext
        // steps, for their conditions leave room for one: it stops the service, where
        // it still runs, and starts it.
        for (step, when) in [
            ("EnableSystemContext", "ENABLE_SYSTEM_CONTEXT=\"1\""),
            ("DisableSystemContext", "ENABLE_SYSTEM_CONTEXT=\"0\""),
            ("KeepSystemContext", "NOT ENABLE_SYSTEM_CONTEXT"),
        ] {
            let runs = wxs.split(&format!("<Custom Action='{step}'")).nth(1);
            let runs = runs.and_then(|runs| runs.split_once('>')?.1.split('<').next());
            let when = format!("{when} AND NOT (REMOVE=\"ALL\")");
            assert_eq!(runs.map(str::trim), Some(when.as_str()), "{step}");
        }
        let restart = secs(crate::app::DEFAULT_RESTART_TIMEOUT_SECS);
        // Not in it: `RegisterService` waits twice more (`MARKED_WAIT_BOUND`), for a
        // service of the old name and for an entry that is being deleted. Only an old
        // product from before `StopServiceForUpgrade` leaves either, and its removal
        // has no such step.
        let whole = old_files_go + asks + asks_longer * 2 + restart * 2;
        assert_eq!(whole, secs(579));
        assert!(whole < INSTALLER_BUDGET);

        // One that fails as late as it can is rolled back after that, and is not over
        // in time: `RollbackSystemContext`, the old product's `RestartServiceOnRollback`,
        // each with a start that may still be under way, and `StartServiceAfterError`.
        // The watcher ends such an installer and runs the package once more
        // ([`recover_wedged_install`]).
        let again = "ExeCommand='restart-service --timeout-secs ";
        let again = wxs
            .split(again)
            .nth(1)
            .and_then(|s| s.split('\'').next()?.parse().ok());
        let again = secs(again.expect("the rollback's restart has a limit"));
        let back = dll(&["STOP_BOUND", "START_BOUND"]);
        let rolled_back = whole + (asks_longer + restart * 3) + (asks_longer + again * 3) + back;
        assert_eq!(rolled_back, secs(1251));
        assert!(rolled_back > INSTALLER_BUDGET);
    }

    /// The same for the per-user package, whose steps leave most of that time. What
    /// `schtasks` takes has no limit of its own.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_per_user_updates_installer_has_the_time_for_its_steps() {
        use crate::service::user_task::{LAUNCHER_CHECK_EVERY, LAUNCHER_CHECK_LOOKS};
        use crate::service::windows::USER_STOP_GRACE;
        let secs = Duration::from_secs;
        let launcher = include_str!("../../roomlerdw/src/main.rs");
        let [asks, asks_longer] = ["ASKS_FOR", "THEY_ASK_FOR"].map(|name| limit_in(launcher, name));
        // The old product's `UnregisterAutostart`, then `CleanupLegacyPerMachine`,
        // `StopOldDaemon` and `RegisterAutostart`.
        let registers = LAUNCHER_CHECK_EVERY * LAUNCHER_CHECK_LOOKS;
        let whole = asks * 2 + (asks_longer + USER_STOP_GRACE) + (asks_longer + registers);
        assert_eq!(whole, secs(95));
        // Where it goes through, `CleanOldFolder` comes after the commit (#5330).
        let ends = include_str!("../../roomlerdw/src/ends.rs");
        let goes_through = whole + asks + limit_in(ends, "OLD_FOLDER_BOUND");
        assert_eq!(goes_through, secs(190));
        assert!(goes_through < INSTALLER_BUDGET);
        // Failed as late as it can, which is before the commit: `AutostartBackOnRollback`
        // registers once more, and `DaemonBackOnRollback` starts. Windows Installer starts `roomlerd.exe` itself
        // there, so no launcher asks.
        let rolled_back = whole + registers;
        assert_eq!(rolled_back, secs(105));
        assert!(rolled_back * 5 <= INSTALLER_BUDGET);
    }

    // P4b: pure path derivation behind the folder-rename fallback.
    // LOCALAPPDATA / ProgramFiles are always set on a real Windows
    // session (and on the Windows CI runners), so asserting suffixes
    // is host-state-independent.
    #[cfg(target_os = "windows")]
    #[test]
    fn renamed_daemon_candidate_targets_the_roomler_dir() {
        use crate::updater::WindowsInstallFlavour;
        let per_user = renamed_daemon_candidate(WindowsInstallFlavour::PerUser)
            .expect("install root env var set on Windows");
        assert!(
            per_user.ends_with(
                std::path::Path::new("Programs")
                    .join(crate::updater::INSTALL_FOLDER_NAME)
                    .join("roomlerd.exe")
            ),
            "unexpected perUser candidate {}",
            per_user.display()
        );
        let per_machine = renamed_daemon_candidate(WindowsInstallFlavour::PerMachine)
            .expect("ProgramFiles env var set on Windows");
        assert!(
            per_machine.ends_with(
                std::path::Path::new(crate::updater::INSTALL_FOLDER_NAME).join("roomlerd.exe")
            ) && per_machine
                .to_string_lossy()
                .to_lowercase()
                .contains("program files"),
            "unexpected perMachine candidate {}",
            per_machine.display()
        );
    }

    // Staged-copy watcher: the origin path decides the flavour; the
    // watcher's own %TEMP% location must not. `None` keeps the old
    // own-path classification (a test binary runs from target\ →
    // PerUser).
    #[cfg(target_os = "windows")]
    #[test]
    fn install_flavour_prefers_origin_path() {
        use crate::updater::WindowsInstallFlavour;
        assert_eq!(
            install_flavour(Some(std::path::Path::new(
                r"C:\Program Files\Roomler\roomlerd.exe"
            ))),
            WindowsInstallFlavour::PerMachine
        );
        assert_eq!(
            install_flavour(Some(std::path::Path::new(
                r"C:\Users\x\AppData\Local\Programs\Roomler\roomlerd.exe"
            ))),
            WindowsInstallFlavour::PerUser
        );
        assert_eq!(install_flavour(None), WindowsInstallFlavour::PerUser);
    }

    /// #5122 — the retry after a kill installs the MSI whatever the registry says
    /// now: named a release, it could go out with `REINSTALL=ALL` for a product whose
    /// suspended install Windows Installer undoes first, and install nothing.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_retry_of_a_killed_installer_names_no_release() {
        use crate::updater::WindowsInstallFlavour;
        let msi = Path::new(r"C:\staged\r.msi");
        let pid = retry_killed_installer(
            msi,
            Some(Path::new(r"C:\Program Files\Roomler\roomlerd.exe")),
            |path, flavour, release| {
                assert_eq!(path, msi);
                assert_eq!(flavour, WindowsInstallFlavour::PerMachine);
                assert_eq!(release, None, "it could ask for REINSTALL=ALL");
                Ok(7)
            },
        );
        assert_eq!(pid.expect("spawned"), 7);
    }

    /// FR-67 P1 — the watcher must not wait for an install that already
    /// finished.
    ///
    /// On Linux both install paths complete inside the daemon: the tarball path
    /// installs inline and returns `std::process::id()`, and the `.deb` path
    /// `wait()`s on its child and returns an already-reaped pid. Polling that pid
    /// means the watcher's only exit condition is its own parent's death — and
    /// that death is exactly what tears down the unit's cgroup and kills it. The
    /// result was `last-install.json` frozen at `InProgress` on every Linux host,
    /// one of them still naming `agent-v0.4.16` while running 0.4.50.
    ///
    /// ⚠️ The first assertion is the load-bearing one and it is the shape of the
    /// real bug: the daemon's own pid, an install that is already done. It fails
    /// against the previous code, which called `wait_for_pid` unconditionally.
    ///
    /// ⚠️ The second pins what must NOT change — a genuinely asynchronous
    /// installer (msiexec, `installer -pkg`) is still waited on, because
    /// `recover_wedged_install` depends on observing its exit.
    /// FR-67 — the settle is exposure, not safety, once the install is done.
    ///
    /// `POST_INSTALL_SETTLE` exists for one documented reason: a cargo-wix MSI
    /// sometimes fsyncs after the installer process exits. That is a claim about
    /// an installer we *watched exit*. When the install completed synchronously
    /// it finished before this watcher existed, so there is nothing to settle.
    ///
    /// ⚠️ Field-measured on three hosts, 2026-09-06: with the wait skipped the
    /// watcher STILL died inside this 2 s sleep — the cgroup teardown that
    /// follows the daemon's exit landed first, and `last-install.json` stayed at
    /// `InProgress` despite the watcher having started and logged. The sleep was
    /// the whole remaining exposure window.
    ///
    /// ⚠️ The second assertion is the one that must not regress: an installer we
    /// genuinely waited on keeps the pause, because that is the case the
    /// constant was written for.
    #[test]
    fn a_synchronous_install_has_nothing_to_settle_for() {
        assert_eq!(
            settle_before_probe(true),
            Duration::ZERO,
            "the install finished before this process existed; the pause is pure              exposure to the teardown that is about to kill us"
        );

        assert_eq!(
            settle_before_probe(false),
            POST_INSTALL_SETTLE,
            "an installer we watched exit keeps the pause — cargo-wix can fsync              after process exit, which is why the constant exists"
        );
    }

    #[test]
    fn the_watcher_never_waits_on_an_already_completed_install() {
        assert!(
            !should_wait_for_installer(std::process::id(), true),
            "an install that already completed must not be waited on: the pid is this process or a corpse, and the wait ends only when we are killed"
        );

        assert!(
            should_wait_for_installer(4242, false),
            "a genuinely asynchronous installer must still be waited on; Windows wedge recovery depends on observing its exit"
        );

        assert!(
            !should_wait_for_installer(0, false),
            "pid 0 is not waitable — kill(0, 0) addresses the whole process group, so the poll would succeed forever"
        );
    }

    /// FR-67 P3 — the read half keeps "no record" and "a record whose verdict
    /// never came" as two words. The second is the shape this FR was opened
    /// on: `InProgress` for `agent-v0.4.16`, written 2026-08-29, still there
    /// on a host running 0.4.50. One word for both would have hidden it.
    #[test]
    fn summarize_keeps_absent_and_in_progress_apart() {
        let path = std::path::Path::new("/root/.local/share/roomler/logs/last-install.json");
        let absent = summarize(Ok(None), Some(path));
        assert_eq!(absent.status, LastInstallStatus::ABSENT);
        assert_eq!(absent.expected_version, None);
        assert_eq!(absent.started_unix, None);
        assert_eq!(
            absent.path.as_deref(),
            Some(path.display().to_string().as_str())
        );

        let frozen = summarize(
            Ok(Some(InstallOutcome {
                installer_pid: 4242,
                installer_path: "/tmp/roomlerd-0.4.16.deb".into(),
                expected_version: "agent-v0.4.16".into(),
                started_unix: 1_756_475_398,
                finished_unix: None,
                installer_exit_code: None,
                new_binary_path: None,
                new_binary_version: None,
                status: InstallStatus::InProgress,
                note: String::new(),
                daemon: None,
                watcher: None,
                missing_service: None,
            })),
            Some(path),
        );
        assert_eq!(frozen.status, LastInstallStatus::IN_PROGRESS);
        assert_eq!(frozen.expected_version.as_deref(), Some("agent-v0.4.16"));
        assert_eq!(frozen.started_unix, Some(1_756_475_398));
        assert_eq!(frozen.finished_unix, None);
        assert_eq!(frozen.note, None, "an empty note is no note");
        assert_ne!(frozen.status, absent.status);
        // A day later it has not reported; a minute later it may still be
        // the watcher at work (Windows: waiting on msiexec).
        assert!(frozen.never_reported(1_756_475_398 + 86_400));
        assert!(!frozen.never_reported(1_756_475_398 + 60));
        assert!(!absent.never_reported(u64::MAX));

        // The verdict the fleet reads today (mars, 0.4.172, 2026-10-25).
        let ok = summarize(
            Ok(Some(InstallOutcome {
                installer_pid: 2_289_990,
                installer_path:
                    "/tmp/roomlerd-update.73eYDG/roomlerd-0.4.172-x86_64-unknown-linux-gnu.deb"
                        .into(),
                expected_version: "agent-v0.4.172".into(),
                started_unix: 1_792_967_966,
                finished_unix: Some(1_792_967_966),
                installer_exit_code: Some(0),
                new_binary_path: Some("/usr/bin/roomlerd".into()),
                new_binary_version: Some("roomlerd 0.4.172".into()),
                status: InstallStatus::SucceededVerified,
                note: "new binary at /usr/bin/roomlerd reports roomlerd 0.4.172".into(),
                daemon: None,
                watcher: None,
                missing_service: None,
            })),
            Some(path),
        );
        assert_eq!(ok.status, LastInstallStatus::SUCCEEDED_VERIFIED);
        assert!(ok.is_verified_success());
        assert_eq!(ok.new_binary_version.as_deref(), Some("roomlerd 0.4.172"));
        assert_eq!(ok.installer_exit_code, Some(0));
        assert_eq!(
            ok.note.as_deref(),
            Some("new binary at /usr/bin/roomlerd reports roomlerd 0.4.172")
        );
    }

    /// FR-67 P3 — a record that is there and does not parse is its own word,
    /// carrying the error chain: not `Absent` (the file exists), not a
    /// verdict (there is none to read).
    #[test]
    fn summarize_unreadable_carries_the_error_chain() {
        let err = anyhow::anyhow!("expected value at line 1 column 1")
            .context("parsing /x/last-install.json");
        let li = summarize(Err(err), Some(std::path::Path::new("/x/last-install.json")));
        assert_eq!(li.status, LastInstallStatus::UNREADABLE);
        let note = li.note.as_deref().unwrap_or_default();
        assert!(
            note.contains("parsing /x/last-install.json") && note.contains("line 1 column 1"),
            "the whole chain, not the outermost context: {note}"
        );
        assert_eq!(li.expected_version, None);
    }

    /// #3302 — one watcher's life, in two crates. The reader calls a record stale
    /// at the moment the daemon may settle it.
    #[test]
    fn the_wire_and_the_watcher_agree_on_its_life() {
        assert_eq!(
            WATCHER_LIFETIME.as_secs(),
            LastInstallStatus::STALE_AFTER_SECS
        );
    }

    /// FR-67 P3 — the word on the wire IS the word in the file. The file is
    /// serde's spelling of `InstallStatus`; the wire is [`InstallStatus::word`];
    /// an operator grepping `SucceededVerified` must hit both, and the
    /// watcher's own `post-install verdict: {:?}` line prints the same.
    #[test]
    fn install_status_words_match_the_file_spelling() {
        for st in [
            InstallStatus::InProgress,
            InstallStatus::SucceededVerified,
            InstallStatus::SucceededUnverified,
            InstallStatus::InstallerFailed,
            InstallStatus::Timeout,
            InstallStatus::WatcherStopped,
        ] {
            let in_file = serde_json::to_string(&st).unwrap();
            assert_eq!(in_file, format!("\"{}\"", st.word()), "{st:?}");
            assert_eq!(
                format!("{st:?}"),
                st.word(),
                "the verdict log line spells it the same"
            );
        }
        // And the two words only the reader can say are not among them.
        assert_ne!(LastInstallStatus::ABSENT, InstallStatus::InProgress.word());
        assert!(serde_json::from_str::<InstallStatus>("\"Absent\"").is_err());
        assert!(serde_json::from_str::<InstallStatus>("\"Unreadable\"").is_err());
    }

    /// FR-67 P3 — what wakes an operator and what does not: a verified
    /// success and no record are INFO; so is a watcher that can still be at
    /// work. A record frozen past the watcher's whole budget, an unreadable
    /// file and every non-verified verdict are WARN.
    #[test]
    fn startup_level_warns_on_everything_but_the_quiet_states() {
        let base = LastInstallStatus {
            status: LastInstallStatus::SUCCEEDED_VERIFIED.into(),
            expected_version: Some("agent-v0.4.172".into()),
            new_binary_version: Some("roomlerd 0.4.172".into()),
            started_unix: Some(1_000_000),
            finished_unix: Some(1_000_000),
            installer_exit_code: Some(0),
            note: None,
            path: None,
            daemon: None,
        };
        let with = |status: &str| LastInstallStatus {
            status: status.into(),
            ..base.clone()
        };
        let now = 1_000_000 + 30;
        assert_eq!(startup_level(&base, now), tracing::Level::INFO);
        assert_eq!(
            startup_level(&with(LastInstallStatus::ABSENT), now),
            tracing::Level::INFO
        );
        assert_eq!(
            startup_level(&with(LastInstallStatus::IN_PROGRESS), now),
            tracing::Level::INFO,
            "30 s in, the watcher may still be waiting on the installer"
        );
        assert_eq!(
            startup_level(&with(LastInstallStatus::IN_PROGRESS), 1_000_000 + 86_400),
            tracing::Level::WARN,
            "a day later nothing is still writing it"
        );
        for st in [
            LastInstallStatus::SUCCEEDED_UNVERIFIED,
            LastInstallStatus::INSTALLER_FAILED,
            LastInstallStatus::TIMEOUT,
            LastInstallStatus::WATCHER_STOPPED,
            LastInstallStatus::UNREADABLE,
            "SomeFutureWord",
        ] {
            assert_eq!(startup_level(&with(st), now), tracing::Level::WARN, "{st}");
        }
    }

    /// The wedged log, or the copy kept before it, is in use: the retry's way goes on
    /// soon, nothing is said to be kept that is not, and the next one is kept.
    #[cfg(windows)]
    #[test]
    fn a_wedged_log_in_use_holds_nothing_up() {
        use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
        let tmp = tempfile::tempdir().unwrap();
        let (log, dir) = (tmp.path().join("x.msi.log"), tmp.path().join("logs"));
        std::fs::create_dir_all(&dir).unwrap();
        let slot = dir.join("msi-wedged.log");
        let keep = || {
            let (log, dir) = (log.clone(), dir.clone());
            within(LOG_ASKS * 6, move || keep_wedged_log(&log, &dir)).expect("it waits")
        };
        std::fs::write(&log, "first").unwrap();
        assert_eq!(keep().as_ref(), Some(&slot));
        std::fs::write(&log, "second").unwrap();
        for in_use in [&log, &slot] {
            let holder = Holder::of(in_use, Kind::Batch);
            assert_eq!(keep(), None, "{in_use:?}");
            drop(holder);
            assert_eq!(std::fs::read_to_string(&slot).unwrap(), "first");
        }
        assert_eq!(keep().as_ref(), Some(&slot));
        assert_eq!(std::fs::read_to_string(&slot).unwrap(), "second");
    }

    /// The record is in use at look after look: it is asked for until it is free, ever
    /// less often, and a record too young is waited out as it says.
    #[tokio::test(start_paused = true)]
    async fn a_record_is_looked_at_until_it_is_settled() {
        let young = Again::After(Duration::from_secs(7));
        let mut answers = [Some(Again::OnceFree); 8].to_vec();
        answers.extend([Some(young), None]);
        let mut answers = answers.into_iter();
        let start = tokio::time::Instant::now();
        let mut looks = Vec::new();
        let first = answers.next().unwrap();
        until_settled(first, || {
            looks.push(start.elapsed().as_secs());
            answers.next().expect("no look after it is settled")
        })
        .await;
        let waits: Vec<u64> = std::iter::once(looks[0])
            .chain(looks.windows(2).map(|w| w[1] - w[0]))
            .collect();
        assert_eq!(waits, [60, 120, 240, 480, 960, 1920, 3600, 3600, 7]);
    }

    /// #2107 — the copy is what outlives the staging sweep, and the slot before it
    /// is what a second wedge on the next update does not cost.
    #[test]
    fn a_wedged_log_is_kept_and_the_one_before_it_too() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("x.msi.log");
        let dir = tmp.path().join("logs");
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(keep_wedged_log(&log, &dir), None, "no log, nothing kept");

        std::fs::write(&log, "first wedge").unwrap();
        let kept = keep_wedged_log(&log, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "first wedge");

        std::fs::write(&log, "second wedge").unwrap();
        assert_eq!(keep_wedged_log(&log, &dir).unwrap(), kept);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "second wedge");
        let prev = dir.join("msi-wedged.prev.log");
        assert_eq!(std::fs::read_to_string(&prev).unwrap(), "first wedge");

        std::fs::write(&log, "third wedge").unwrap();
        keep_wedged_log(&log, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&prev).unwrap(), "second wedge");
    }

    #[test]
    fn version_matches_when_output_contains_triple() {
        assert!(version_matches("roomlerd 0.1.50", "agent-v0.1.50"));
        assert!(version_matches("roomlerd 0.1.50", "0.1.50"));
        assert!(version_matches("roomlerd 0.1.50", "v0.1.50"));
        assert!(version_matches("roomlerd 1.2.3 (some-build-id)", "v1.2.3"));
        // RETIRED-NAME-ANCHOR(2): a ROLLBACK re-runs the previous binary, which
        // still prints the pre-FR-21 name. Prefix tolerance is the contract.
        assert!(version_matches("roomler-agent 0.1.50", "agent-v0.1.50"));
    }

    /// #2724 — `self-update` restarts the daemon beside it only onto a
    /// binary that answers as the release it just installed.
    #[test]
    fn a_daemon_beside_self_update_is_restarted_only_onto_the_proven_release() {
        assert_eq!(
            beside_daemon_after_install(Some("roomlerd 0.4.156\n"), "0.4.156"),
            BesideDaemon::Restart
        );
        assert_eq!(
            beside_daemon_after_install(Some("roomlerd 0.4.156"), "agent-v0.4.156"),
            BesideDaemon::Restart
        );
        // The old binary still in place (the CLI ran from somewhere else).
        assert!(matches!(
            beside_daemon_after_install(Some("roomlerd 0.4.155"), "0.4.156"),
            BesideDaemon::Leave(why) if why.contains("0.4.155") && why.contains("0.4.156")
        ));
        // A file that does not run is never restarted onto.
        assert!(matches!(
            beside_daemon_after_install(None, "0.4.156"),
            BesideDaemon::Leave(why) if why.contains("did not answer")
        ));
    }

    #[test]
    fn version_does_not_match_different_triple() {
        assert!(!version_matches("roomlerd 0.1.49", "agent-v0.1.50"));
        assert!(!version_matches("roomlerd 1.0.0", "agent-v0.0.1"));
        assert!(!version_matches(
            "totally unrelated string",
            "agent-v0.1.50"
        ));
    }

    #[test]
    fn version_does_not_match_unparseable_tag() {
        // We refuse to match against malformed tags so a
        // server-side typo can't smuggle a "successful" verdict
        // through.
        assert!(!version_matches("roomlerd 0.1.50", "not-a-version"));
        assert!(!version_matches("roomlerd 0.1.50", ""));
    }

    #[test]
    fn outcome_round_trips_through_json() {
        let outcome = InstallOutcome {
            installer_pid: 1234,
            installer_path: "C:/temp/foo.msi".into(),
            expected_version: "agent-v0.1.50".into(),
            started_unix: 100,
            finished_unix: Some(200),
            installer_exit_code: Some(0),
            new_binary_path: Some("C:/agent.exe".into()),
            new_binary_version: Some("roomlerd 0.1.50".into()),
            status: InstallStatus::SucceededVerified,
            note: "ok".into(),
            daemon: None,
            watcher: None,
            missing_service: None,
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains("\"installer_pid\":1234"));
        assert!(json.contains("\"status\":\"SucceededVerified\""));
        let parsed: InstallOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, outcome, "round-trip must preserve all fields");
    }

    #[test]
    fn outcome_serialises_pending_state_with_optional_fields_null() {
        let outcome = InstallOutcome {
            installer_pid: 1,
            installer_path: "x".into(),
            expected_version: "v0.0.1".into(),
            started_unix: 0,
            finished_unix: None,
            installer_exit_code: None,
            new_binary_path: None,
            new_binary_version: None,
            status: InstallStatus::InProgress,
            note: "".into(),
            daemon: None,
            watcher: None,
            missing_service: None,
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains("\"finished_unix\":null"));
        assert!(json.contains("\"installer_exit_code\":null"));
        assert!(json.contains("\"status\":\"InProgress\""));
    }

    #[test]
    fn install_status_serialises_as_pascal_case() {
        // Lock the wire format — operators are likely to grep
        // last-install.json by status string, and we don't want a
        // refactor that flips this to snake_case to silently break
        // their dashboards.
        let cases = [
            (InstallStatus::InProgress, "\"InProgress\""),
            (InstallStatus::SucceededVerified, "\"SucceededVerified\""),
            (
                InstallStatus::SucceededUnverified,
                "\"SucceededUnverified\"",
            ),
            (InstallStatus::InstallerFailed, "\"InstallerFailed\""),
            (InstallStatus::WatcherStopped, "\"WatcherStopped\""),
            (InstallStatus::Timeout, "\"Timeout\""),
        ];
        for (status, expected) in cases {
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(json, expected);
        }
    }

    #[test]
    fn only_a_failed_install_starts_a_per_user_daemon() {
        for (status, want) in [
            (InstallStatus::InProgress, false),
            (InstallStatus::SucceededVerified, false),
            (InstallStatus::SucceededUnverified, false),
            (InstallStatus::InstallerFailed, true),
            (InstallStatus::Timeout, true),
        ] {
            assert_eq!(user_daemon_needs_a_start(&status), want, "{status:?}");
        }
    }

    // ── #2711 — the service settle ───────────────────────────────────────

    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// How long a start the fake accepts spends in START_PENDING.
    const FAKE_START_TAKES: Duration = Duration::from_millis(300);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A scripted SCM on a fake clock. `timeline` is the service's state
    /// from each instant on; a start the fake accepts owns the next
    /// [`FAKE_START_TAKES`] (START_PENDING, then RUNNING — or STOPPED again
    /// with `dies_on_start`), and later script entries still happen, which is
    /// how a stop arriving after a start is written.
    struct FakeScm {
        clock: Rc<Cell<Duration>>,
        timeline: Vec<(Duration, ServiceLook)>,
        /// What each start answers, in order; once empty, a start is accepted.
        answers: VecDeque<Result<(), u32>>,
        dies_on_start: bool,
        /// When each start came, and the state it found.
        starts: Vec<(Duration, ServiceLook)>,
    }

    impl FakeScm {
        fn new(clock: &Rc<Cell<Duration>>, timeline: &[(u64, ServiceLook)]) -> Self {
            Self {
                clock: clock.clone(),
                timeline: timeline.iter().map(|(t, l)| (ms(*t), *l)).collect(),
                answers: VecDeque::new(),
                dies_on_start: false,
                starts: Vec::new(),
            }
        }

        fn at(&self, t: Duration) -> ServiceLook {
            self.timeline
                .iter()
                .rev()
                .find(|(from, _)| *from <= t)
                .map_or(ServiceLook::Stopped, |(_, l)| *l)
        }
    }

    impl ServiceHandle for FakeScm {
        fn look(&mut self) -> ServiceLook {
            self.at(self.clock.get())
        }

        fn start(&mut self) -> Result<(), u32> {
            let now = self.clock.get();
            let state = self.at(now);
            self.starts.push((now, state));
            match (self.answers.pop_front().unwrap_or(Ok(())), state) {
                (Ok(()), ServiceLook::Stopped) => {
                    let settled = now + FAKE_START_TAKES;
                    let after = if self.dies_on_start {
                        ServiceLook::Stopped
                    } else {
                        ServiceLook::Running
                    };
                    self.timeline
                        .retain(|(from, _)| *from <= now || *from > settled);
                    self.timeline.push((now, ServiceLook::StartPending));
                    self.timeline.push((settled, after));
                    // Stable: at one instant, the entry pushed last wins.
                    self.timeline.sort_by_key(|(from, _)| *from);
                    Ok(())
                }
                // The SCM still holds an instance: a running one, or a
                // STOP_PENDING one — the same 1056 either way.
                (Ok(()), _) => Err(1056),
                (Err(code), _) => Err(code),
            }
        }
    }

    /// Run the settle against `scm`; returns it and when the watch ended.
    fn settle(scm: &mut FakeScm) -> (ServiceSettle, Duration) {
        let clock = scm.clock.clone();
        let tick = clock.clone();
        let s = settle_service("Roomler", scm, || clock.get(), |d| tick.set(tick.get() + d));
        (s, scm.clock.get())
    }

    /// The field read of 2026-10-22: the watcher's turn came while Restart
    /// Manager's late stop was still in flight (STOP_PENDING), and the stop
    /// completed 1.1 s later. The old one-shot `sc start` got 1056 here and
    /// recorded "already running"; the host stayed down 30 minutes.
    ///
    /// ⚠️ The load-bearing assertion is the second: nothing is started while
    /// the stop is pending (that answer would be 1056 and prove nothing),
    /// and the service IS started the moment it reads STOPPED.
    #[test]
    fn the_2711_race_a_pending_stop_is_waited_out_then_started() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(
            &clock,
            &[(0, ServiceLook::StopPending), (1_100, ServiceLook::Stopped)],
        );
        let (s, ended) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Running);
        assert_eq!(
            scm.starts,
            vec![(ms(1_500), ServiceLook::Stopped)],
            "started exactly once, at the first STOPPED read — never into the pending stop"
        );
        assert_eq!(
            s.seen,
            vec![
                ServiceLook::StopPending,
                ServiceLook::Stopped,
                ServiceLook::Running
            ]
        );
        assert!(
            ended >= ms(1_800) + SERVICE_STABLE_FOR,
            "RUNNING is believed only after it held for the window (ended at {ended:?})"
        );
        assert_eq!(
            s.describe(),
            "running (1 start; seen StopPending→Stopped→Running)"
        );
    }

    /// The other half of 2026-10-22: Restart Manager's stop reached the
    /// SCM 3.9 s AFTER the new host started. A watcher that believed its
    /// first RUNNING read would have walked away from a host about to stop.
    #[test]
    fn running_is_believed_only_once_it_has_held() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(
            &clock,
            &[
                (0, ServiceLook::Running),
                (3_900, ServiceLook::StopPending),
                (12_300, ServiceLook::Stopped),
            ],
        );
        let (s, _) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Running);
        assert_eq!(s.starts, 1, "the late stop is caught and undone once");
        assert_eq!(
            s.seen,
            vec![
                ServiceLook::Running,
                ServiceLook::StopPending,
                ServiceLook::Stopped,
                ServiceLook::Running
            ]
        );
    }

    /// The common install: the service runs, the watcher touches nothing.
    #[test]
    fn a_healthy_install_starts_nothing() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(&clock, &[(0, ServiceLook::Running)]);
        let (s, ended) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Running);
        assert!(scm.starts.is_empty());
        assert!(
            (SERVICE_STABLE_FOR..SERVICE_STABLE_FOR + ms(1_000)).contains(&ended),
            "{ended:?}"
        );
        assert_eq!(s.describe(), "running (0 starts; seen Running)");
    }

    /// 1056 is not "running": it means the SCM still holds an instance,
    /// which is also what it says for a STOP_PENDING service. So a 1056
    /// answer never ends the watch — the next read decides.
    #[test]
    fn a_1056_answer_never_ends_the_watch() {
        assert_eq!(start_refusal(1056), None);

        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(&clock, &[(0, ServiceLook::Stopped)]);
        scm.answers.push_back(Err(1056));
        let (s, _) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Running);
        assert_eq!(s.starts, 2, "the refused start is followed by a real one");
        assert_eq!(s.refused, Some(1056));
    }

    /// A refusal the watcher cannot act past ends the watch at once, and
    /// says which it was — never a silent "ok".
    #[test]
    fn refusals_end_the_watch_and_name_themselves() {
        for (code, verdict) in [
            (5, ServiceVerdict::Denied),
            (1058, ServiceVerdict::Disabled),
            (1060, ServiceVerdict::NotInstalled),
            (1072, ServiceVerdict::NotInstalled),
        ] {
            let clock = Rc::new(Cell::new(Duration::ZERO));
            let mut scm = FakeScm::new(&clock, &[(0, ServiceLook::Stopped)]);
            scm.answers.push_back(Err(code));
            let (s, ended) = settle(&mut scm);
            assert_eq!(s.verdict, verdict, "code {code}");
            assert_eq!((s.starts, s.refused), (1, Some(code)), "code {code}");
            assert_eq!(
                ended,
                Duration::ZERO,
                "code {code}: no waiting after a final answer"
            );
        }
    }

    /// A host that dies at every start is not the watcher's to loop on:
    /// [`MAX_SERVICE_STARTS`], then the SCM's recovery actions own it.
    #[test]
    fn a_service_that_keeps_stopping_gets_bounded_starts() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(&clock, &[(0, ServiceLook::Stopped)]);
        scm.dies_on_start = true;
        let (s, _) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Stopped);
        assert_eq!(s.starts, MAX_SERVICE_STARTS);
        assert!(
            s.describe()
                .starts_with("STOPPED — could not start it (3 starts;"),
            "{}",
            s.describe()
        );
    }

    /// Every wait is bounded by the budget, whatever the service does.
    #[test]
    fn the_budget_bounds_a_transition_that_never_ends() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut scm = FakeScm::new(&clock, &[(0, ServiceLook::StopPending)]);
        let (s, ended) = settle(&mut scm);

        assert_eq!(s.verdict, ServiceVerdict::Unsettled);
        assert!(
            scm.starts.is_empty(),
            "a pending stop is never started into"
        );
        assert!(
            (SERVICE_SETTLE_BUDGET..=SERVICE_SETTLE_BUDGET + SERVICE_POLL).contains(&ended),
            "{ended:?}"
        );
    }

    /// No service, or no way to read it: nothing to wait for.
    #[test]
    fn missing_or_unreadable_ends_at_once() {
        for (look, verdict) in [
            (ServiceLook::Missing, ServiceVerdict::NotInstalled),
            // #5098 — an entry marked for deletion is no service to wait for.
            (ServiceLook::Marked, ServiceVerdict::NotInstalled),
            (ServiceLook::Unreadable, ServiceVerdict::Unreadable),
        ] {
            let clock = Rc::new(Cell::new(Duration::ZERO));
            let mut scm = FakeScm::new(&clock, &[(0, look)]);
            let (s, ended) = settle(&mut scm);
            assert_eq!((s.verdict, s.starts, ended), (verdict, 0, Duration::ZERO));
        }
    }

    /// The decision for every read, inside and at the edge of the windows.
    #[test]
    fn next_service_step_for_every_read() {
        use ServiceLook as L;
        use ServiceStep as S;
        use ServiceVerdict as V;
        let early = ms(1_000);
        let late = SERVICE_SETTLE_BUDGET;
        let cases = [
            (L::Running, Duration::ZERO, 0, early, S::Wait),
            (L::Running, SERVICE_STABLE_FOR - ms(1), 0, early, S::Wait),
            (
                L::Running,
                SERVICE_STABLE_FOR,
                0,
                early,
                S::Done(V::Running),
            ),
            (L::Running, ms(2_000), 0, late, S::Done(V::RunningBriefly)),
            (L::Stopped, Duration::ZERO, 0, early, S::Start),
            (
                L::Stopped,
                Duration::ZERO,
                MAX_SERVICE_STARTS - 1,
                early,
                S::Start,
            ),
            (
                L::Stopped,
                Duration::ZERO,
                MAX_SERVICE_STARTS,
                early,
                S::Done(V::Stopped),
            ),
            (L::Stopped, Duration::ZERO, 0, late, S::Done(V::Stopped)),
            (L::StopPending, Duration::ZERO, 0, early, S::Wait),
            (L::StartPending, Duration::ZERO, 0, early, S::Wait),
            (L::Paused, Duration::ZERO, 0, early, S::Wait),
            (
                L::StopPending,
                Duration::ZERO,
                0,
                late,
                S::Done(V::Unsettled),
            ),
            (L::Paused, Duration::ZERO, 0, late, S::Done(V::Unsettled)),
            (
                L::Missing,
                Duration::ZERO,
                0,
                early,
                S::Done(V::NotInstalled),
            ),
            (
                L::Unreadable,
                Duration::ZERO,
                0,
                early,
                S::Done(V::Unreadable),
            ),
        ];
        for (look, running_for, starts, elapsed, want) in cases {
            assert_eq!(
                next_service_step(look, running_for, starts, elapsed),
                want,
                "{look:?} running_for={running_for:?} starts={starts} elapsed={elapsed:?}"
            );
        }
    }

    /// A flapping service cannot grow the note without bound.
    #[test]
    fn the_trail_is_capped() {
        let seen: Vec<ServiceLook> = (0..30)
            .map(|i| {
                if i % 2 == 0 {
                    ServiceLook::Running
                } else {
                    ServiceLook::StopPending
                }
            })
            .collect();
        let s = ServiceSettle {
            verdict: ServiceVerdict::Unsettled,
            starts: 0,
            seen,
            refused: None,
        };
        let trail = s.trail();
        assert_eq!(trail.matches('→').count(), ServiceSettle::TRAIL_MAX);
        assert!(trail.ends_with("→…+18"), "{trail}");
    }

    // ─── FR-150 P1b — the per-user relaunch ladder ─────────────────────────

    /// A scripted person: the daemon comes up `after` the step named `by`
    /// (`"install"`: by itself, the install's own one-shot, counted from the
    /// start). `start` answers as the task does: refused while there is no
    /// task, until `register` puts one back.
    ///
    /// #5362 — the process that started the watcher ends at `starter_ends`. Where
    /// that is the daemon (`leaves`), its task drops every start until then.
    ///
    /// #5378 — the task runs one instance: it drops a start, and says it took it,
    /// while a rollback's daemon is still ending (until `rollbacks_ends`) and once it
    /// has started one. The launcher is outside the task and starts one each time.
    struct ScriptedUser {
        clock: Rc<Cell<Duration>>,
        by: Option<&'static str>,
        after: Duration,
        up_at: Option<Duration>,
        task: bool,
        refuse_register: bool,
        asked: Vec<&'static str>,
        starter_ends: Duration,
        leaves: Leaves,
        starter_waits: Vec<Duration>,
        rollbacks_ends: Duration,
        /// How long the task takes to answer a start.
        answers_after: Duration,
        /// How many daemons the ladder's own starts began.
        begun: u32,
    }

    /// #5362 — whether the process that started the watcher is the daemon.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Leaves {
        /// It is the `self-update` command, or nobody's number was handed over.
        No,
        /// A daemon that holds its stop event until it ends: an update's.
        Up,
        /// One that never had it: the crash-loop rollback begins before it does.
        Unseen,
    }

    impl ScriptedUser {
        fn new(by: Option<&'static str>, after_s: u64) -> Self {
            let clock = Rc::new(Cell::new(Duration::ZERO));
            let after = Duration::from_secs(after_s);
            Self {
                up_at: (by == Some("install")).then_some(after),
                clock,
                by,
                after,
                task: true,
                refuse_register: false,
                asked: Vec::new(),
                starter_ends: Duration::ZERO,
                leaves: Leaves::No,
                starter_waits: Vec::new(),
                rollbacks_ends: Duration::ZERO,
                answers_after: Duration::ZERO,
                begun: 0,
            }
        }

        /// Started by a process that ends `ends_s` after the install.
        fn started_by(mut self, leaves: Leaves, ends_s: u64) -> Self {
            self.leaves = leaves;
            self.starter_ends = Duration::from_secs(ends_s);
            self
        }

        fn is_leaving(&self) -> bool {
            self.leaves != Leaves::No && self.clock.get() < self.starter_ends
        }

        fn step(&mut self, s: &'static str) {
            self.asked.push(s);
            if self.by == Some(s) && self.up_at.is_none() {
                self.up_at = Some(self.clock.get() + self.after);
            }
        }
    }

    impl UserDaemonHandle for ScriptedUser {
        fn starter_ended(&mut self, budget: Duration) -> bool {
            self.starter_waits.push(budget);
            let now = self.clock.get();
            let until = now + budget;
            self.clock.set(self.starter_ends.clamp(now, until));
            self.starter_ends <= until
        }
        fn up(&mut self) -> bool {
            (self.leaves == Leaves::Up && self.is_leaving())
                || self.up_at.is_some_and(|t| self.clock.get() >= t)
        }
        fn start(&mut self) -> Result<(), String> {
            let now = self.clock.get();
            self.clock.set(now + self.answers_after);
            if self.is_leaving() || now < self.rollbacks_ends || self.up_at.is_some() {
                self.asked.push("start");
                return Ok(());
            }
            if !self.task {
                self.asked.push("start");
                return Err("no auto-start task is registered".into());
            }
            self.begun += 1;
            self.step("start");
            Ok(())
        }
        fn register(&mut self) -> Result<(), String> {
            if self.refuse_register {
                self.asked.push("register");
                return Err("exit 1: Access is denied".into());
            }
            self.task = true;
            self.step("register");
            Ok(())
        }
        fn launch(&mut self) -> Result<(), String> {
            self.begun += 1;
            self.step("launch");
            Ok(())
        }
    }

    fn run_ladder(went_through: bool, host: &mut ScriptedUser) -> (InstallDaemon, Duration) {
        let (found, took, so_far) = run_ladder_and_its_record(went_through, host);
        assert_eq!(so_far, [], "nothing is slow here");
        (found, took)
    }

    /// The ladder, and each thing it had written before its answer.
    fn run_ladder_and_its_record(
        went_through: bool,
        host: &mut ScriptedUser,
    ) -> (InstallDaemon, Duration, Vec<InstallDaemon>) {
        let (now, tick) = (host.clock.clone(), host.clock.clone());
        let mut written = Vec::new();
        let found = relaunch_user_daemon(
            went_through,
            host,
            move || now.get(),
            move |d| tick.set(tick.get() + d),
            |so_far| written.push(so_far.clone()),
        );
        (found, host.clock.get(), written)
    }

    /// FR-150 P1b — the install's own one-shot brings the daemon back: no
    /// rung is taken, and the look ends when it comes up.
    #[test]
    fn a_daemon_back_by_its_own_one_shot_takes_no_rung() {
        let mut host = ScriptedUser::new(Some("install"), 70);
        let (found, took) = run_ladder(true, &mut host);
        assert_eq!(
            found,
            InstallDaemon {
                running: true,
                how: Some(InstallDaemon::BY_THE_TASK.into()),
                rungs: vec![],
            }
        );
        assert!(host.asked.is_empty(), "{:?}", host.asked);
        assert_eq!(took, Duration::from_secs(70));
    }

    /// FR-150 P1b — each rung, when it is the one that brings the daemon
    /// back: what was asked, in order, and what the record says.
    #[test]
    fn each_rung_brings_the_daemon_back_and_says_so() {
        // `service start`: the task is there and the account may run it (C2).
        let mut host = ScriptedUser::new(Some("start"), 5);
        let (found, took) = run_ladder(true, &mut host);
        assert_eq!(
            found.how.as_deref(),
            Some(InstallDaemon::STARTED_THROUGH_THE_TASK)
        );
        assert!(found.running);
        assert_eq!(
            found.rungs,
            [
                "not up 120 s after the install",
                "service start: asked",
                "service start again after 3 s: asked",
            ]
        );
        assert_eq!(host.asked, ["start", "start"]);
        assert_eq!(took, Duration::from_secs(125));

        // `service install`: the task was gone (C12), registered again.
        let mut host = ScriptedUser::new(Some("register"), 3);
        host.task = false;
        let (found, _) = run_ladder(true, &mut host);
        assert_eq!(
            found.how.as_deref(),
            Some(InstallDaemon::AFTER_THE_TASK_WAS_REGISTERED_AGAIN)
        );
        assert_eq!(
            found.rungs,
            [
                "not up 120 s after the install",
                "service start: no auto-start task is registered",
                "not up 30 s later",
                "service install: asked",
                "service start: asked",
            ]
        );
        assert_eq!(host.asked, ["start", "register", "start"]);

        // The launcher itself (D2): the task cannot start it and cannot be
        // registered again.
        let mut host = ScriptedUser::new(Some("launch"), 4);
        host.task = false;
        host.refuse_register = true;
        let (found, _) = run_ladder(true, &mut host);
        assert_eq!(found.how.as_deref(), Some(InstallDaemon::OUTSIDE_ITS_TASK));
        assert!(found.running);
        assert_eq!(
            found.rungs,
            [
                "not up 120 s after the install",
                "service start: no auto-start task is registered",
                "not up 30 s later",
                "service install: exit 1: Access is denied",
                "service start: no auto-start task is registered",
                "not up 30 s later",
                "the launcher: asked",
            ]
        );
        assert_eq!(host.asked, ["start", "register", "start", "launch"]);
    }

    /// FR-150 P1b — nothing brings it back: every rung is taken, the record
    /// says each answer and `running: false`, and the ladder ends on its own
    /// clock.
    #[test]
    fn no_rung_brings_it_back_and_the_record_says_each_answer() {
        let mut host = ScriptedUser::new(None, 0);
        let (found, took) = run_ladder(true, &mut host);
        assert!(!found.running);
        assert_eq!(found.how, None);
        assert_eq!(
            found.rungs,
            [
                "not up 120 s after the install",
                "service start: asked",
                "service start again after 3 s: asked",
                "not up 30 s later",
                "service install: asked",
                "service start: asked",
                "not up 30 s later",
                "the launcher: asked",
                "not up 30 s later",
            ]
        );
        assert_eq!(
            host.asked,
            ["start", "start", "register", "start", "launch"]
        );
        assert_eq!(took, Duration::from_secs(120 + 3 * 30));
    }

    /// #5378 — the first start meets the daemon a rollback started, which is still
    /// ending, and the task drops it. The second one, 3 s later, starts the new daemon:
    /// not the next rung, 30 s later. One that ends later than that has the next rung,
    /// as before.
    #[test]
    fn a_start_that_met_a_daemon_still_ending_is_asked_for_again() {
        for ends in [1, 3] {
            let mut host = ScriptedUser::new(Some("start"), 2);
            host.rollbacks_ends = Duration::from_secs(ends);
            let (found, took) = run_ladder(false, &mut host);
            assert_eq!(
                found,
                InstallDaemon {
                    running: true,
                    how: Some(InstallDaemon::STARTED_THROUGH_THE_TASK.into()),
                    rungs: vec![
                        "service start: asked".into(),
                        "service start again after 3 s: asked".into(),
                    ],
                },
                "{ends}"
            );
            assert_eq!(host.asked, ["start", "start"], "{ends}");
            assert_eq!(host.begun, 1, "{ends}");
            assert_eq!(took, Duration::from_secs(3 + 2), "{ends}");
        }

        let mut host = ScriptedUser::new(Some("start"), 2);
        host.rollbacks_ends = Duration::from_secs(4);
        let (found, took) = run_ladder(false, &mut host);
        assert!(found.running, "{found:?}");
        assert_eq!(host.asked, ["start", "start", "register", "start"]);
        assert_eq!(host.begun, 1);
        assert_eq!(took, Duration::from_secs(30 + 2));
    }

    /// #5378 — the first start began a daemon that is only slow to come up: it is
    /// asked for again, and one daemon runs. One that is up by then is not asked for
    /// again.
    #[test]
    fn a_daemon_that_is_slow_to_come_up_is_not_started_twice() {
        for (slow, asked) in [
            (0, &["start"][..]),
            (3, &["start"]),
            (4, &["start", "start"]),
            (30, &["start", "start"]),
        ] {
            let mut host = ScriptedUser::new(Some("start"), slow);
            let (found, took) = run_ladder(false, &mut host);
            assert_eq!(host.begun, 1, "{slow}: {:?}", host.asked);
            assert_eq!(host.asked, asked, "{slow}");
            assert!(found.running, "{slow}: {found:?}");
            assert_eq!(
                found.how.as_deref(),
                Some(InstallDaemon::STARTED_THROUGH_THE_TASK),
                "{slow}"
            );
            assert_eq!(took, Duration::from_secs(slow), "{slow}");
        }
    }

    /// #5378 — the second start is within the first one's wait, its own time too: no
    /// rung is over later than before.
    #[test]
    fn the_second_start_takes_no_time_of_its_own() {
        for answers in [0, 2, 26] {
            let mut host = ScriptedUser::new(None, 0);
            host.answers_after = Duration::from_secs(answers);
            let (found, took) = run_ladder(false, &mut host);
            assert!(!found.running, "{found:?}");
            let starts = host.asked.iter().filter(|s| **s == "start").count();
            assert_eq!(starts, 3);
            assert_eq!(took, Duration::from_secs(2 * answers + 3 * 30), "{answers}");
        }
    }

    /// FR-150 P1b — an install that did not go through waits for no one-shot:
    /// the first rung at once, as #3292's start did; and a daemon a rollback
    /// already started is left alone.
    #[test]
    fn a_failed_install_starts_at_the_first_rung() {
        let mut host = ScriptedUser::new(Some("start"), 2);
        let (found, took) = run_ladder(false, &mut host);
        assert_eq!(
            found.how.as_deref(),
            Some(InstallDaemon::STARTED_THROUGH_THE_TASK)
        );
        assert_eq!(found.rungs, ["service start: asked"]);
        assert_eq!(took, Duration::from_secs(2));

        let mut host = ScriptedUser::new(Some("install"), 0);
        let (found, took) = run_ladder(false, &mut host);
        assert_eq!(found.how.as_deref(), Some(InstallDaemon::BY_THE_TASK));
        assert!(host.asked.is_empty(), "{:?}", host.asked);
        assert_eq!(took, Duration::ZERO);
    }

    /// #5362 — the daemon that began the update is up at the first look and gone at
    /// 3 s: it is not the one that stays, and the task starts another. The same for
    /// the rollback's, which holds no stop event while it leaves: a start before its
    /// end would be dropped.
    #[test]
    fn the_daemon_that_leaves_is_not_the_one_that_stays() {
        for leaves in [Leaves::Up, Leaves::Unseen] {
            let mut host = ScriptedUser::new(Some("start"), 2).started_by(leaves, 3);
            let (found, took) = run_ladder(false, &mut host);
            assert_eq!(
                found,
                InstallDaemon {
                    running: true,
                    how: Some(InstallDaemon::STARTED_THROUGH_THE_TASK.into()),
                    rungs: vec!["service start: asked".into()],
                }
            );
            assert_eq!(host.asked, ["start"]);
            assert_eq!(took, Duration::from_secs(5));
        }
    }

    /// #5362 — the `self-update` command leaves, and the daemon beside it stays: it
    /// is found, and no second one is started.
    #[test]
    fn a_daemon_beside_the_self_update_command_is_found() {
        let mut host = ScriptedUser::new(Some("install"), 0).started_by(Leaves::No, 2);
        let (found, took) = run_ladder(false, &mut host);
        assert_eq!(found.how.as_deref(), Some(InstallDaemon::BY_THE_TASK));
        assert!(found.running && found.rungs.is_empty(), "{found:?}");
        assert!(host.asked.is_empty(), "{:?}", host.asked);
        assert_eq!(took, Duration::from_secs(2));
    }

    /// #5362 — a daemon that takes longer to leave than its own steps may never
    /// counts as running. The record says so meanwhile, and again right before the
    /// start, which comes when it has ended.
    #[test]
    fn a_daemon_that_leaves_late_is_followed_by_another() {
        let mut host = ScriptedUser::new(Some("start"), 2).started_by(Leaves::Up, 45);
        let (found, took, so_far) = run_ladder_and_its_record(false, &mut host);
        let slow = "the program that began the update has not ended after 32 s";
        assert_eq!(
            found,
            InstallDaemon {
                running: true,
                how: Some(InstallDaemon::STARTED_THROUGH_THE_TASK.into()),
                rungs: vec![
                    slow.into(),
                    "it ended after 45 s".into(),
                    "service start: asked".into(),
                ],
            }
        );
        assert_eq!(took, Duration::from_secs(47));
        let written: Vec<_> = so_far.iter().map(|d| (d.running, d.rungs.len())).collect();
        assert_eq!(written, [(false, 1), (false, 2)], "{so_far:?}");
        assert_eq!(so_far[0].rungs, [slow]);
    }

    /// #5362 — one that never leaves: the wait ends, no daemon is said to run, and
    /// the task is registered again, whose own starts come later.
    #[test]
    fn a_daemon_that_never_leaves_is_not_said_to_run() {
        let never = u64::MAX;
        for refused in [false, true] {
            let mut host = ScriptedUser::new(Some("start"), 2).started_by(Leaves::Up, never);
            host.refuse_register = refused;
            let (found, took, so_far) = run_ladder_and_its_record(false, &mut host);
            assert!(!found.running && found.how.is_none(), "{found:?}");
            assert!(so_far.iter().all(|d| !d.running), "{so_far:?}");
            let mut rungs = vec![
                "the program that began the update has not ended after 32 s",
                "nor after 240 s, so no daemon can be started yet",
            ];
            if refused {
                rungs.push("service install: exit 1: Access is denied");
            } else {
                rungs.push("service install: asked");
                rungs.push(
                    "the task starts the daemon by itself within 10 minutes, once that program \
                     has ended",
                );
            }
            assert_eq!(found.rungs, rungs);
            assert_eq!(host.asked, ["register"]);
            assert_eq!(took, starter::WAITED_FOR);
        }
    }

    /// #5362 — an install that went through waits for nobody: not one look, step or
    /// second more than before, whoever began it.
    #[test]
    fn an_install_that_went_through_does_not_wait_for_its_starter() {
        let mut host = ScriptedUser::new(Some("install"), 70).started_by(Leaves::Unseen, u64::MAX);
        let (found, took) = run_ladder(true, &mut host);
        assert_eq!(found.how.as_deref(), Some(InstallDaemon::BY_THE_TASK));
        assert!(found.rungs.is_empty(), "{found:?}");
        assert!(host.starter_waits.is_empty(), "{:?}", host.starter_waits);
        assert_eq!(took, Duration::from_secs(70));
    }

    /// #5362 — each daemon that is started leaves at once
    /// (`daemon_error::leaves_for_an_install`): an install runs, and this update's
    /// verdict could not be written, or a person has begun an install of ours since.
    /// The record is right that none runs, and a one-shot of the task that a rung
    /// registered brings it back after the ladder.
    #[test]
    fn beside_another_install_the_tasks_own_start_comes_after_the_ladder() {
        let mut host = ScriptedUser::new(Some("register"), 180).started_by(Leaves::Up, 3);
        let (found, took) = run_ladder(false, &mut host);
        assert!(!found.running, "{found:?}");
        assert_eq!(
            host.asked,
            ["start", "start", "register", "start", "launch"]
        );
        assert_eq!(took, Duration::from_secs(3 + 3 * 30));
        host.clock.set(Duration::from_secs(3 + 30 + 180));
        assert!(host.up());
    }

    /// #5362 — the first wait is what a daemon's own steps may take, one after the
    /// other. The 15 s are `signaling`'s for a socket that takes no write.
    #[test]
    fn the_first_wait_covers_the_steps_of_a_daemon_that_leaves() {
        let steps = crate::signaling::PEER_CLOSE_BUDGET
            + Duration::from_secs(15)
            + crate::runtime_exit::OTHER_LOOPS_BUDGET
            + crate::run_end::MARK_BUDGET
            + crate::runtime_exit::SHUTDOWN_BUDGET
            + crate::EXIT_DNS_PURGE_WAIT;
        assert_eq!(starter::ENDS_WITHIN, steps);
    }

    /// FR-150 P1b's kill switch: `0` keeps master's arm, anything else the
    /// ladder.
    #[test]
    fn the_switch_keeps_masters_start_after_a_failure() {
        assert!(watcher_relaunch_wanted(None));
        assert!(watcher_relaunch_wanted(Some("1")));
        assert!(watcher_relaunch_wanted(Some("")));
        assert!(!watcher_relaunch_wanted(Some("0")));
        assert!(!watcher_relaunch_wanted(Some(" 0 ")));
    }

    /// FR-150 P1b — the record's `daemon` field round-trips through the file,
    /// and a record an older watcher wrote, without it, still parses.
    #[test]
    fn the_records_daemon_field_round_trips_and_an_old_record_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        let mut outcome = unreported("agent-v0.4.251", 1000);
        outcome.status = InstallStatus::SucceededVerified;
        outcome.daemon = Some(InstallDaemon {
            running: false,
            how: None,
            rungs: vec![
                "not up 120 s after the install".into(),
                "service start: asked".into(),
            ],
        });
        write_outcome_at(&path, &outcome).unwrap();
        assert_eq!(read_outcome_at(&path).unwrap(), outcome);

        let old = serde_json::json!({
            "installer_pid": 2876,
            "installer_path": "C:\\T\\roomlerd-0.4.228-x86_64-pc-windows-msvc.msi",
            "expected_version": "agent-v0.4.228",
            "started_unix": 1_795_185_131u64,
            "finished_unix": 1_795_185_138u64,
            "installer_exit_code": 0,
            "new_binary_path": "C:\\P\\roomlerd.exe",
            "new_binary_version": "roomlerd 0.4.228",
            "status": "SucceededVerified",
            "note": "new binary reports roomlerd 0.4.228"
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let back = read_outcome_at(&path).unwrap();
        assert_eq!(back.daemon, None);
        assert_eq!(back.status, InstallStatus::SucceededVerified);
        let summary = summarize(Ok(Some(back)), Some(path.as_path()));
        assert_eq!(summary.daemon, None);
        let summary = summarize(Ok(Some(outcome)), Some(path.as_path()));
        assert_eq!(summary.daemon.map(|d| d.running), Some(false));
    }

    /// #5098 — the record's `missing_service` field round-trips through the file,
    /// a record of an older watcher parses without it, and what a client gets of
    /// the record is as it was: the words are in its note.
    #[test]
    fn the_records_missing_service_round_trips_and_an_old_record_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        let mut outcome = unreported("agent-v0.4.253", 1000);
        outcome.status = InstallStatus::InstallerFailed;
        write_outcome_at(&path, &outcome).unwrap();
        let without = std::fs::read_to_string(&path).unwrap();
        assert!(!without.contains("missing_service"), "{without}");
        assert_eq!(read_outcome_at(&path).unwrap().missing_service, None);

        outcome.missing_service = Some(MissingService {
            registered: true,
            steps: vec!["service install --as-service: done".into()],
        });
        outcome.note = "installer exited with 1603; service Roomler: running".into();
        write_outcome_at(&path, &outcome).unwrap();
        assert_eq!(read_outcome_at(&path).unwrap(), outcome);
        let summary = summarize(Ok(Some(outcome)), Some(path.as_path()));
        assert_eq!(summary.status, LastInstallStatus::INSTALLER_FAILED);
        assert!(summary.note.unwrap().ends_with("service Roomler: running"));
    }

    /// #4302 — the record's `watcher` field round-trips through the file, an empty
    /// `held` is left out of it, and a record an older watcher wrote still parses.
    #[test]
    fn the_records_watcher_field_round_trips_and_an_old_record_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        let mut outcome = unreported("agent-v0.4.234", 1000);
        outcome.watcher = Some(InstallWatcher {
            pid: 4242,
            held: vec!["one.dll".into(), "two.dll".into()],
        });
        write_outcome_at(&path, &outcome).unwrap();
        assert_eq!(read_outcome_at(&path).unwrap(), outcome);

        outcome.watcher = Some(InstallWatcher {
            pid: 4242,
            held: Vec::new(),
        });
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains("\"watcher\":{\"pid\":4242}"), "{json}");
        let back: InstallOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(back, outcome);

        let old = serde_json::json!({
            "installer_pid": 2876,
            "installer_path": "C:\\T\\roomlerd-0.4.233-perMachine-x86_64-pc-windows-msvc.msi",
            "expected_version": "agent-v0.4.233",
            "started_unix": 1_795_185_131u64,
            "finished_unix": null,
            "installer_exit_code": null,
            "new_binary_path": null,
            "new_binary_version": null,
            "status": "InProgress",
            "note": ""
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let back = read_outcome_at(&path).unwrap();
        assert_eq!(back.watcher, None);
        assert_eq!(back.status, InstallStatus::InProgress);
        let json = serde_json::to_string(&back).unwrap();
        assert!(!json.contains("watcher"), "{json}");
    }

    /// #4302 — a record settled for a watcher that never came back says what that
    /// watcher held in the install folder, on both settle branches; a record of an
    /// older watcher, which names no watcher, keeps today's note.
    #[test]
    fn a_settled_note_says_what_the_watcher_held() {
        let held = InstallWatcher {
            pid: 4242,
            held: vec!["one.dll".into(), "two.dll".into()],
        };
        let mut o = unreported("agent-v0.4.234", 1000);
        o.watcher = Some(held.clone());
        assert_eq!(
            settle_unreported(&mut o, "0.4.234", 1010, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert!(o.note.contains("no verdict"), "{}", o.note);
        assert!(
            o.note.ends_with(
                "; the watcher (pid 4242) held these files in the install folder when it \
                 began: one.dll, two.dll"
            ),
            "{}",
            o.note
        );

        let life = WATCHER_LIFETIME.as_secs();
        let mut o = unreported("agent-v0.4.234", 1000);
        o.watcher = Some(InstallWatcher {
            pid: 77,
            held: Vec::new(),
        });
        assert_eq!(
            settle_unreported(&mut o, "0.4.233", 1000 + life, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::WatcherStopped);
        assert!(o.note.contains("agent-v0.4.234"), "{}", o.note);
        assert!(
            o.note.ends_with(
                "; the watcher (pid 77) held no file in the install folder when it began"
            ),
            "{}",
            o.note
        );

        // Too soon: the note is not touched, the watcher's facts included.
        let mut o = unreported("agent-v0.4.234", 1000);
        o.watcher = Some(held);
        assert!(matches!(
            settle_unreported(&mut o, "0.4.233", 1010, || false),
            Settle::TooSoon(_)
        ));
        assert_eq!(o.note, "");

        let mut o = unreported("agent-v0.4.234", 1000);
        assert_eq!(
            settle_unreported(&mut o, "0.4.234", 1010, || false),
            Settle::Settled
        );
        assert_eq!(
            o.note,
            "the watcher left no verdict; this daemon is 0.4.234, and has stayed up on it"
        );
        assert!(!o.note.contains("pid"), "{}", o.note);
    }

    /// #4302 — the install folder's files among a module list, compared the way
    /// Windows compares paths: case, the `\\?\` prefix, a trailing separator and
    /// `/` do not matter; another folder and a subfolder are not the folder.
    #[cfg(target_os = "windows")]
    #[test]
    fn held_in_compares_folders_the_way_windows_does() {
        let modules: Vec<PathBuf> = [
            r"C:\Program Files\Roomler\roomlerd.exe",
            r"C:\Windows\SYSTEM32\ntdll.dll",
            r"\\?\C:\PROGRAM FILES\roomler\TWO.dll",
            r"C:/Program Files/Roomler/one.dll",
            r"C:\Program Files\Roomler\sub\other.dll",
            r"C:\Program Files\Roomler2\roomlerd.exe",
            r"C:\Program Files\Roomler\two.dll",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let want = vec![
            "one.dll".to_string(),
            "roomlerd.exe".to_string(),
            "two.dll".to_string(),
        ];
        for dir in [
            r"C:\Program Files\Roomler",
            r"c:\program files\roomler\",
            r"\\?\C:\Program Files\Roomler",
        ] {
            assert_eq!(held_in(&modules, Path::new(dir)), want, "{dir}");
        }
        assert!(held_in(&modules, Path::new(r"C:\Windows\Temp")).is_empty());
    }

    /// #4302 — the module list this process reads of itself: the executable
    /// first, `ntdll.dll` in it, and the watcher's own entry from it.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_watcher_reads_its_own_modules() {
        let modules = own_modules();
        let exe = std::env::current_exe().unwrap();
        let first = modules.first().expect("a module list");
        assert_eq!(
            crate::win_service::companion_procs::normalize(first),
            crate::win_service::companion_procs::normalize(&exe),
            "{modules:?}"
        );
        assert!(
            modules.iter().any(|m| m
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("ntdll.dll"))),
            "{modules:?}"
        );

        // Started from the install folder itself: it holds its own executable.
        let me = watcher_self(Some(&exe));
        assert_eq!(me.pid, std::process::id());
        let own = exe.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(me.held.contains(&own), "{:?}", me.held);
        assert_eq!(watcher_self(None).held, me.held);

        // A staged copy whose install folder it holds nothing of.
        let elsewhere = std::env::temp_dir()
            .join("w4302-no-such-folder")
            .join("roomlerd.exe");
        assert!(watcher_self(Some(&elsewhere)).held.is_empty());
    }

    /// The files in `dir`, by name, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// #4302 — a record is written to a fresh file and renamed over the old one,
    /// never rewritten in place: a second name of the old file still reads the old
    /// record whole, and no fresh file is left behind.
    #[test]
    fn a_record_write_replaces_the_file_and_never_rewrites_it_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        write_outcome_at(&path, &unreported("agent-v0.4.300", 1000)).unwrap();
        let old = dir.path().join("old-name.json");
        std::fs::hard_link(&path, &old).unwrap();

        let mut verdict = unreported("agent-v0.4.300", 1000);
        verdict.status = InstallStatus::SucceededVerified;
        verdict.note = "the watcher's verdict".into();
        write_outcome_at(&path, &verdict).unwrap();

        assert_eq!(read_outcome_at(&path).unwrap(), verdict);
        assert_eq!(
            read_outcome_at(&old).unwrap(),
            unreported("agent-v0.4.300", 1000),
            "the old file was rewritten in place"
        );
        assert_eq!(names_in(dir.path()), ["last-install.json", "old-name.json"]);
    }

    /// #4302 — each write has a fresh file of its own, named for this process.
    #[test]
    fn each_record_write_has_a_fresh_file_of_its_own() {
        let path = Path::new("logs").join("last-install.json");
        let (a, b) = (fresh_record_path(&path), fresh_record_path(&path));
        assert_ne!(a, b);
        for fresh in [&a, &b] {
            assert_eq!(fresh.parent(), path.parent());
            let name = fresh.file_name().unwrap().to_string_lossy().into_owned();
            let pid = format!("last-install.json.{}-", std::process::id());
            assert!(name.starts_with(&pid) && name.ends_with(".tmp"), "{name}");
        }
    }

    /// #4302 — writers on several threads leave one whole record, and no fresh
    /// file.
    #[test]
    fn writers_on_several_threads_leave_one_whole_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let path = &path;
                s.spawn(move || {
                    for n in 0..25u64 {
                        let mut o = unreported("agent-v0.4.300", t * 100 + n);
                        o.note = "x".repeat(usize::try_from(n * 40).unwrap());
                        write_outcome_at(path, &o).unwrap();
                    }
                });
            }
        });
        read_outcome_at(&path).unwrap();
        assert_eq!(names_in(dir.path()), ["last-install.json"]);
    }

    /// #4302 — the console control handler's lock: taken when free or poisoned,
    /// given up once its wait is over.
    #[test]
    fn a_lock_within_its_wait_or_none() {
        let lock = Mutex::new(());
        assert!(lock_within(&lock, Duration::ZERO).is_some());

        let held = lock.lock().unwrap();
        let start = Instant::now();
        assert!(lock_within(&lock, Duration::from_millis(60)).is_none());
        assert!(start.elapsed() >= Duration::from_millis(60));
        drop(held);

        let poisoned = Mutex::new(());
        let _ = std::panic::catch_unwind(|| {
            let _g = poisoned.lock().unwrap();
            panic!("a writer panicked");
        });
        assert!(poisoned.is_poisoned());
        assert!(lock_within(&poisoned, Duration::ZERO).is_some());
    }

    /// #4302 — every console control event: Ctrl+C, Ctrl+Break and a closed
    /// console are noted, before or after the verdict as the record stands; a
    /// log-off, a shut-down or anything else is not. None is ever handled, so
    /// Windows' own handler still ends the watcher.
    #[test]
    fn a_console_event_is_noted_and_never_handled() {
        let (before, after) = (Some(STOPPED_BEFORE_VERDICT), Some(STOPPED_AFTER_VERDICT));
        for (event, want_before, want_after) in [
            (CTRL_C_EVENT, before, after),
            (CTRL_BREAK_EVENT, before, after),
            (CTRL_CLOSE_EVENT, before, after),
            (CTRL_LOGOFF_EVENT, None, None),
            (CTRL_SHUTDOWN_EVENT, None, None),
            (3, None, None),
            (4, None, None),
            (7, None, None),
            (u32::MAX, None, None),
        ] {
            assert_eq!(
                console_event_answer(event, false),
                (want_before, false),
                "{event}"
            );
            assert_eq!(
                console_event_answer(event, true),
                (want_after, false),
                "{event}"
            );
        }
    }

    /// #4302 — the events are the ones `wincon.h` names.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_console_events_are_windows_own() {
        use windows_sys::Win32::System::Console as c;
        assert_eq!(
            [
                CTRL_C_EVENT,
                CTRL_BREAK_EVENT,
                CTRL_CLOSE_EVENT,
                CTRL_LOGOFF_EVENT,
                CTRL_SHUTDOWN_EVENT
            ],
            [
                c::CTRL_C_EVENT,
                c::CTRL_BREAK_EVENT,
                c::CTRL_CLOSE_EVENT,
                c::CTRL_LOGOFF_EVENT,
                c::CTRL_SHUTDOWN_EVENT
            ]
        );
    }

    /// #4889 — how long a note waits for the record's lock in a test that is not
    /// about that wait: long enough that only a hang fails it. The module's other
    /// tests write records of their own under the same process-wide lock, on
    /// parallel threads, and on a loaded host one held it past
    /// [`CONSOLE_NOTE_WAIT`]: the note gave up, and the test of what it writes
    /// failed.
    const TEST_NOTE_WAIT: Duration = Duration::from_secs(30);

    /// #4302 — the handler's note lands in the record on disk: after a note the
    /// watcher already wrote, before or after the verdict as the record stands.
    /// A log-off leaves the record as it was, and with no record nothing is
    /// written. Each note waits [`TEST_NOTE_WAIT`] for the lock, so a `false` is
    /// the event's or the record's own, never a busy lock's: the handler's bound
    /// has a test of its own.
    #[test]
    fn a_console_stop_is_noted_in_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");

        let mut waiting = unreported("agent-v0.4.300", 1000);
        waiting.note =
            "installer wedged (no exit in 600s); killing msiexec and retrying once".into();
        write_outcome_at(&path, &waiting).unwrap();
        assert!(!note_console_event_at(
            &path,
            CTRL_LOGOFF_EVENT,
            TEST_NOTE_WAIT
        ));
        assert_eq!(read_outcome_at(&path).unwrap(), waiting);

        assert!(note_console_event_at(&path, CTRL_C_EVENT, TEST_NOTE_WAIT));
        let o = read_outcome_at(&path).unwrap();
        assert_eq!(o.status, InstallStatus::InProgress);
        assert_eq!(
            o.note,
            format!("{}; {STOPPED_BEFORE_VERDICT}", waiting.note)
        );

        let mut verdict = unreported("agent-v0.4.300", 1000);
        verdict.status = InstallStatus::SucceededVerified;
        write_outcome_at(&path, &verdict).unwrap();
        assert!(note_console_event_at(
            &path,
            CTRL_CLOSE_EVENT,
            TEST_NOTE_WAIT
        ));
        let o = read_outcome_at(&path).unwrap();
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert_eq!(o.note, STOPPED_AFTER_VERDICT);
        assert_eq!(names_in(dir.path()), ["last-install.json"]);

        let none = dir.path().join("absent").join("last-install.json");
        assert!(!note_console_event_at(&none, CTRL_C_EVENT, TEST_NOTE_WAIT));
        assert!(!none.exists());
    }

    /// #4302, #4889 — the handler's bound: while another thread holds the
    /// record's lock, a note with [`CONSOLE_NOTE_WAIT`] gives up once that wait is
    /// over, and the record stays as it was. The holder lets go once the note has
    /// returned, or after [`TEST_NOTE_WAIT`], so a note that never gives up fails
    /// here instead of hanging.
    #[test]
    fn a_console_note_gives_up_while_another_thread_holds_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("last-install.json");
        let waiting = unreported("agent-v0.4.300", 1000);
        write_outcome_at(&path, &waiting).unwrap();

        let (noted, took) = std::thread::scope(|s| {
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
            s.spawn(move || {
                let _held = record_lock();
                held_tx.send(()).unwrap();
                let _ = done_rx.recv_timeout(TEST_NOTE_WAIT);
            });
            held_rx.recv().unwrap();
            let start = Instant::now();
            let noted = note_console_event_at(&path, CTRL_C_EVENT, CONSOLE_NOTE_WAIT);
            let took = start.elapsed();
            drop(done_tx);
            (noted, took)
        });
        assert!(!noted, "noted while another thread held the record");
        assert!(took >= CONSOLE_NOTE_WAIT, "gave up after {took:?}");
        assert_eq!(read_outcome_at(&path).unwrap(), waiting);
        assert_eq!(names_in(dir.path()), ["last-install.json"]);
    }

    /// #4302 — a settled record keeps the note its watcher wrote, first, on both
    /// of the settle's branches.
    #[test]
    fn a_settle_keeps_the_watchers_note() {
        let mut o = unreported("agent-v0.4.300", 1000);
        o.note = STOPPED_BEFORE_VERDICT.into();
        assert_eq!(
            settle_unreported(&mut o, "0.4.300", 1300, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::SucceededVerified);
        assert_eq!(
            o.note,
            format!(
                "{STOPPED_BEFORE_VERDICT}; the watcher left no verdict; this daemon is 0.4.300, \
                 and has stayed up on it"
            )
        );

        let mut o = unreported("agent-v0.4.300", 1000);
        o.note = STOPPED_BEFORE_VERDICT.into();
        o.watcher = Some(InstallWatcher {
            pid: 7,
            held: vec![],
        });
        let late = 1000 + WATCHER_LIFETIME.as_secs();
        assert_eq!(
            settle_unreported(&mut o, "0.4.299", late, || false),
            Settle::Settled
        );
        assert_eq!(o.status, InstallStatus::WatcherStopped);
        let life = WATCHER_LIFETIME.as_secs() / 60;
        let first = format!("{STOPPED_BEFORE_VERDICT}; no verdict after {life} min");
        assert!(o.note.starts_with(&first), "{}", o.note);
        assert!(
            o.note.ends_with(
                "; the watcher (pid 7) held no file in the install folder when it began"
            ),
            "{}",
            o.note
        );
    }

    /// FR-145 P2 (AC3) — a process that holds its `service-logs` writes the
    /// install record there by handle, and keeps a wedged attempt's MSI log
    /// with the one before it the same way. With the folder swapped for a
    /// junction before each, they land in a sealed `service-logs` made again
    /// and nothing where the junction leads. At its seam both go by path. In a
    /// child, elevated.
    #[cfg(windows)]
    #[test]
    fn the_record_and_the_wedged_log_go_by_handle_below_the_held_folder() {
        use roomler_node_core::logging::held_logs::test_fixture::{
            CHECKED, Case, child, parent, swap_for_junction,
        };
        let Some(Case {
            root,
            dir,
            elsewhere,
        }) = child(true)
        else {
            let root = tempfile::tempdir().unwrap();
            let case = "the_record_and_the_wedged_log_go_by_handle_below_the_held_folder";
            return parent(module_path!(), case, root.path());
        };
        let empty = |d: &Path| std::fs::read_dir(d).unwrap().next().is_none();
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        swap_for_junction(&dir, &elsewhere);
        let written = write_outcome(&unreported("agent-v0.4.300", 1000)).unwrap();
        assert_eq!(written, dir.join("last-install.json"));
        assert!(
            empty(&elsewhere),
            "the record went where the junction leads"
        );
        assert!(read("last-install.json").contains("agent-v0.4.300"));

        let staged = root.join("x.msi.log");
        std::fs::write(&staged, "first wedge").unwrap();
        swap_for_junction(&dir, &elsewhere);
        let kept = keep_wedged_log(&staged, &dir).unwrap();
        assert_eq!(kept, dir.join("msi-wedged.log"));
        std::fs::write(&staged, "second wedge").unwrap();
        assert_eq!(keep_wedged_log(&staged, &dir).unwrap(), kept);
        assert!(empty(&elsewhere), "the log went where the junction leads");
        assert_eq!(read("msi-wedged.log"), "second wedge");
        assert_eq!(read("msi-wedged.prev.log"), "first wedge");
        println!("{CHECKED}");
    }

    #[cfg(target_os = "windows")]
    fn cmd_exe() -> PathBuf {
        PathBuf::from(std::env::var("SystemRoot").unwrap()).join(r"System32\cmd.exe")
    }

    /// #5098 — a verb of the installed binary runs in that binary's own folder,
    /// whatever folder the watcher runs in.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_verb_runs_in_the_folder_of_its_own_exe() {
        let exe = cmd_exe();
        let (answer, said) = run_and_read(
            &exe,
            &["/c", "cd"],
            Duration::from_secs(60),
            std::process::Stdio::piped(),
        );
        assert_eq!(answer, Ok(()));
        let folder = exe.parent().unwrap().display().to_string();
        assert!(said.trim().eq_ignore_ascii_case(&folder), "{said:?}");
    }

    /// #5098 — what a child said before it was ended is read, though a process it
    /// started still holds its stdout, and so are its error and its exit code.
    #[cfg(target_os = "windows")]
    #[test]
    fn what_a_child_said_before_it_was_ended_is_read() {
        let began = std::time::Instant::now();
        let (answer, said) = run_and_read(
            &cmd_exe(),
            &["/c", "echo Service registered: x& ping -n 60 127.0.0.1 >&2"],
            Duration::from_secs(5),
            std::process::Stdio::piped(),
        );
        assert_eq!(answer, Err("no answer in 5 s".to_string().into()));
        assert!(said.starts_with("Service registered: x"), "{said:?}");
        assert!(began.elapsed() < Duration::from_secs(40));

        let refused = run_bounded(
            &cmd_exe(),
            &["/c", "echo first>&2& echo access is denied>&2& exit 7"],
            Duration::from_secs(60),
        );
        assert_eq!(refused, Err("exit 7: access is denied".to_string().into()));
    }

    // ----- the installed binary while another program has it open -----

    #[cfg(target_os = "windows")]
    use roomler_node_core::no_wait::test_support::{Holder, Kind, done_beside, within};

    /// What a step that must not wait for another program may take besides the
    /// time it asks for.
    #[cfg(target_os = "windows")]
    const AT_ONCE: Duration = Duration::from_secs(5);

    /// While another program has the record open, a status answers at once what
    /// it said before; with nothing said before, that the record did not read.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_status_says_what_it_said_while_the_record_is_in_use() {
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().unwrap();
            let paths = [dir.path().join(RECORD_FILE)];
            write_outcome_at(&paths[0], &unreported("agent-v0.4.221", 1000)).unwrap();
            let last = std::sync::Arc::new(std::sync::Mutex::new(None));
            let ask = |last: &std::sync::Arc<std::sync::Mutex<_>>| {
                let (paths, last) = (paths.clone(), last.clone());
                move || status_or_last(&paths, &last)
            };
            let before = ask(&last)();
            assert_eq!(before.expected_version.as_deref(), Some("agent-v0.4.221"));

            let holder = Holder::of(&paths[0], kind);
            let said = done_beside(Some(&holder), AT_ONCE, ask(&last));
            assert_eq!(said.as_ref(), Some(&before), "{kind:?}");
            let nothing_yet = std::sync::Arc::default();
            let said = done_beside(Some(&holder), AT_ONCE, ask(&nothing_yet))
                .unwrap_or_else(|| panic!("{kind:?}: waited for the other program"));
            assert_ne!(said.status, before.status, "{kind:?}");
            assert!(nothing_yet.lock().unwrap().is_none(), "{kind:?}");

            drop(holder);
            write_outcome_at(&paths[0], &unreported("agent-v0.4.222", 2000)).unwrap();
            let now = ask(&last)();
            assert_eq!(now.expected_version.as_deref(), Some("agent-v0.4.222"));
        }
    }

    /// A record that another program has open is not waited for. Whoever settles
    /// it looks again.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_record_in_use_is_settled_at_a_later_look() {
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(RECORD_FILE);
            write_outcome_at(&path, &unreported("agent-v0.4.221", 1000)).unwrap();
            let holder = Holder::of(&path, kind);
            let settle = {
                let paths = [path.clone()];
                move || settle_record_in(&paths, "0.4.221", 1400, || false)
            };
            let said = done_beside(Some(&holder), AT_ONCE, settle.clone())
                .unwrap_or_else(|| panic!("{kind:?}: waited for the other program"));
            assert_eq!(said, Some(Again::OnceFree), "{kind:?}");
            drop(holder);
            assert_eq!(settle(), None);
            let settled = read_outcome_at(&path).unwrap();
            assert_eq!(settled.status, InstallStatus::SucceededVerified, "{kind:?}");
        }
    }

    /// A new binary that another program has open cannot be asked for its version.
    /// The installer went through, so the verdict is "unverified", with the reason,
    /// and the watcher goes on to the service. No second install and no forced end
    /// comes of it: neither the verdict nor the record of #5125 counts a failure.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_new_binary_in_use_is_unverified_and_the_watcher_goes_on() {
        for kind in Kind::STOP_A_READ {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("roomlerd.exe");
            std::fs::write(&exe, "no program").unwrap();
            let _holder = Holder::of(&exe, kind);
            let looked_at = within(HELD_WAIT + AT_ONCE, move || {
                let mut outcome = unreported("agent-v0.4.300", 1000);
                verify_binary_at(&mut outcome, "agent-v0.4.300", Some(&exe), None);
                outcome
            });
            let outcome =
                looked_at.unwrap_or_else(|| panic!("{kind:?}: waited for the other program"));
            assert_eq!(outcome.status, InstallStatus::SucceededUnverified);
            let said = "another program has it open";
            assert!(outcome.note.contains(said), "{kind:?}: {}", outcome.note);
            assert_eq!(outcome.new_binary_version, None);
            assert!(!user_daemon_needs_a_start(&outcome.status));
            assert!(!crate::held_release::msi_try_counts(Some(0), false));
        }
    }

    /// The binary at its own place answers with another version, and the one in the
    /// renamed folder is in use: the first answer stands, and the watcher goes on.
    /// Free, the second is the verdict.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_binary_in_use_in_the_renamed_folder_leaves_the_first_answer() {
        let dir = tempfile::tempdir().unwrap();
        // A script stands in for each binary: Windows starts it by its full path.
        let (own, renamed) = (dir.path().join("own.cmd"), dir.path().join("renamed.cmd"));
        std::fs::write(&own, "@echo roomlerd 0.4.299\r\n").unwrap();
        std::fs::write(&renamed, "@echo roomlerd 0.4.300\r\n").unwrap();
        let look = {
            let (own, renamed) = (own.clone(), renamed.clone());
            move || {
                let mut outcome = unreported("agent-v0.4.300", 1000);
                let expected = outcome.expected_version.clone();
                verify_binary_at(&mut outcome, &expected, Some(&own), Some(&renamed));
                outcome
            }
        };
        let holder = Holder::of(&renamed, Kind::Batch);
        let outcome = within(VERSION_BUDGET + HELD_WAIT + AT_ONCE, look.clone())
            .expect("waited for the other program");
        assert_eq!(outcome.status, InstallStatus::SucceededUnverified);
        assert_eq!(
            outcome.new_binary_version.as_deref(),
            Some("roomlerd 0.4.299")
        );
        drop(holder);
        let outcome = look();
        assert_eq!(
            outcome.status,
            InstallStatus::SucceededVerified,
            "{outcome:?}"
        );
        assert_eq!(outcome.new_binary_path, Some(renamed.display().to_string()));
    }

    /// A binary in use is waited for no longer than its verb may take, and then
    /// nothing is started.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_verb_of_a_binary_in_use_ends_within_its_budget() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("verb.cmd");
        let ran = dir.path().join("ran");
        std::fs::write(&exe, "@echo ran> ran\r\n").unwrap();
        let holder = Holder::of(&exe, Kind::Rwh);
        let verb = exe.clone();
        let budget = Duration::from_millis(300);
        let began = std::time::Instant::now();
        let answer = within(HELD_WAIT, move || run_bounded(&verb, &["x"], budget));
        assert!(began.elapsed() < HELD_WAIT, "{:?}", began.elapsed());
        let not = answer.expect("waited for the other program").unwrap_err();
        assert!(not.in_use && not.why.contains("was not started"), "{not}");
        assert!(!ran.exists(), "it was started");
        drop(holder);
        assert_eq!(run_bounded(&exe, &["x"], Duration::from_secs(60)), Ok(()));
        assert!(ran.exists());
    }

    /// The same of each library beside it.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_verb_asks_for_the_libraries_of_its_binary_too() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("verb.cmd");
        let ran = dir.path().join("ran");
        std::fs::write(&exe, "@echo ran> ran\r\n").unwrap();
        for library in crate::held_files::LOADED_AT_ITS_START {
            let library = dir.path().join(library);
            std::fs::write(&library, "a library").unwrap();
            let holder = Holder::of(&library, Kind::Batch);
            let verb = exe.clone();
            let budget = Duration::from_millis(300);
            let answer = within(HELD_WAIT, move || run_bounded(&verb, &["x"], budget));
            let not = answer.expect("waited for the other program").unwrap_err();
            assert!(not.in_use && not.why.contains("was not started"), "{not}");
            assert!(not.why.contains(&library.display().to_string()), "{not}");
            assert!(!ran.exists(), "it was started");
            drop(holder);
        }
        assert_eq!(run_bounded(&exe, &["x"], Duration::from_secs(60)), Ok(()));
        assert!(ran.exists());
    }

    /// The binary is kept open for its start alone. Its child is started with handle
    /// inheritance (its output is a pipe) and does not have it either: no handle of
    /// ours is left on the file.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_binary_that_runs_is_not_kept_open() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("runs.exe");
        std::fs::copy(cmd_exe().with_file_name("PING.EXE"), &exe).unwrap();
        let verb = exe.clone();
        let child = std::thread::spawn(move || {
            run_and_read(
                &verb,
                &["-n", "60", "127.0.0.1"],
                Duration::from_secs(15),
                std::process::Stdio::piped(),
            )
        });
        // Windows opens the file of a program that runs for nobody to write.
        let runs = || {
            let open = std::fs::OpenOptions::new().write(true).open(&exe);
            open.is_err_and(|e| e.raw_os_error() == Some(32))
        };
        // Seldom asked: an open to write at the very moment of the start would be
        // in its way.
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while {
            std::thread::sleep(Duration::from_millis(500));
            !runs()
        } {
            assert!(std::time::Instant::now() < end, "it never started");
        }
        // A scanner can have a file this new open for a while, too.
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while let Err(e) = Holder::try_of(&exe, Kind::Batch).map(drop) {
            let now = std::time::Instant::now();
            assert!(now < end, "somebody still has it open: {e}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(runs(), "the child was there to have it");
        let (answer, _) = child.join().unwrap();
        assert_eq!(answer, Err("no answer in 15 s".to_string().into()));
    }
}
