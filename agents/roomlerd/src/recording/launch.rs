// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-85 P1e — who the recorder runs as, and launching it as that.
//!
//! **The identity rule.** Whenever a person is signed in at the device, the
//! recorder runs as THAT person at normal integrity: never SYSTEM, never root,
//! never elevated. A recording is theirs. It goes into their folder, as them,
//! where they can find it and where no one else's rights reach.
//!
//! | This daemon runs as | The recorder runs as |
//! |---|---|
//! | an ordinary user at normal integrity (a per-user install, a user unit) | the same: nothing to change |
//! | an ELEVATED user: the default Windows service worker of a UAC-split administrator (`ROOMLERD_ELEVATE_WORKER`) | a restricted copy of the same token: admin groups deny-only, no privileges, medium integrity |
//! | SYSTEM, with someone signed in at the console | that person's own token |
//! | root on Linux, with someone signed in at the active graphical session | that person: their uid, gid and groups, in their session's environment |
//! | SYSTEM or Linux root, a screen showing that nobody is signed in to: Windows' sign-in screen, a Linux display manager's greeter or root's own desktop, or (Linux) a display or scanout the recorder could reach with no session registered | refused, by name ([`Refusal::LoginScreen`], decision 6): nobody to record as, and someone may be standing at it |
//! | Linux root with no screen anyone could be at: its own virtual desktop or the synthetic test source, or no active graphical session and no display or DRM scanout the recorder could reach | a REMOTE recording only (P1f, [`Identity::Unattended`]): the daemon itself, into the daemon's own folder, locked to the service side; a local one is refused, by name |
//! | root on macOS | refused, by name: a root daemon there has no WindowServer and can never see the screen. A supervised Mac records in its GUI WORKER instead, which is the person, in their session, with the Screen Recording grant it already captures with (the row above; FR-85 P1e-mac) |
//!
//! ⚠️ **A login screen is not "nobody"** (FR-85 decision 6). It shows account
//! names, a person may be standing at it, and nothing on it can say that a
//! recording runs, so the unattended exception is only for a device with no
//! screen anyone could be at. Windows always has one: the console session
//! shows the sign-in screen whenever nobody is signed in, so a Windows service
//! never records unattended.
//!
//! ⚠️ **A restricted COPY, not the linked token.** An elevated administrator's
//! token links to the filtered one, but without `SeTcbPrivilege` (a worker has
//! none) `TokenLinkedToken` hands back an IDENTIFICATION-level token. That kind
//! can be neither impersonated nor launched with. A restricted token made from
//! this process's OWN token is a child of it, which `CreateProcessAsUserW`
//! accepts without `SeAssignPrimaryTokenPrivilege`.
//!
//! ⚠️ **The daemon touches the folder the way the recorder does.** Listing,
//! downloading and deleting recordings run on a thread that impersonates the
//! same token ([`as_identity`]). The folder is the user's to rearrange. A
//! junction or a hard link planted in it would otherwise be followed with
//! SYSTEM's rights, or the elevated token's, and an elevated reader or deleter
//! in a user-writable folder is exactly the medium-to-high primitive this rule
//! exists to avoid. Impersonated, every open is checked against the user's own
//! rights, wherever the path turns out to lead.
//!
//! ⚠️ **On Linux the same rule, by the thread's filesystem identity.** The
//! daemon's own work in the folder runs with the thread's fsuid, fsgid and
//! supplementary groups switched to the person's ([`unix::FsIdentity`]):
//! Linux checks every open against those, and the root capabilities that
//! would bypass the checks leave the thread's effective set with the fsuid.
//! The groups are switched too, by the raw syscall (glibc's `setgroups`
//! would change every thread of the daemon): without that, root's group 0
//! would still open a `root:root 0640` file a link in the folder pointed at.
//!
//! macOS (P1e-mac) is not a drop: nothing root starts can reach the person's
//! GUI session except through `launchctl asuser` and `sudo -u`, and the
//! supervisor already starts one such process, the GUI worker, which holds
//! the grants. A delegated session's `record` channel opens on the worker's
//! peer, so the worker records, and the daemon only carries the record context
//! across (`delegate::SessionParams::record`) and advertises the worker's
//! `record` caps.

use std::ffi::OsString;
use std::path::Path;

/// Who a recorder launched now would run as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    /// This daemon's own identity is already an ordinary user at normal
    /// integrity.
    Inherit,
    /// (Windows) A restricted, medium-integrity copy of this daemon's own,
    /// elevated, token.
    RestrictedCopy,
    /// (Windows) The token of the person signed in at console session
    /// `session`. This daemon is SYSTEM.
    ConsoleUser { session: u32 },
    /// (Linux) The account signed in at the active graphical session, by
    /// uid. This daemon is root.
    SessionUser { uid: u32 },
    /// FR-85 P1f — SYSTEM or root with NOBODY signed in: the daemon itself,
    /// for a REMOTE recording only (a local one needs someone at the device
    /// to ask for it), into the daemon's own folder, locked to the service
    /// side ([`crate::recording::folder::unattended_dir`]). Never a person's
    /// folder: a service writing where a user can plant links is exactly
    /// what the identity rule exists to prevent.
    Unattended,
}

/// Why no recorder can be launched here right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Linux root, and no screen anyone could be at: a host running its own
    /// virtual desktop, or one with no active graphical session and no real
    /// screen the recorder could reach (`unix::shows_a_screen`). A REMOTE
    /// recording takes the unattended exception (P1f).
    NoConsoleUser,
    /// FR-85 decision 6 — SYSTEM (or root on Linux), nobody the recorder can
    /// run as is signed in, but a screen is showing: its login screen
    /// (Windows' sign-in screen; on Linux a display manager's greeter or
    /// root's own desktop), or on Linux a display or scanout the recorder
    /// could reach with no session registered for it. Someone may be
    /// standing at it, and nothing on it can say a recording runs, so this
    /// is never "nobody" for the unattended exception: a remote recording is
    /// refused, by this name.
    LoginScreen,
    /// root on macOS: no WindowServer, so no screen. A supervised Mac records
    /// in its GUI worker (P1e-mac); this refusal is the root daemon's own.
    RootDaemon,
    /// `ROOMLERD_RECORDING=0`: the device's own kill switch.
    SwitchedOff,
    /// #3830 — SYSTEM or root, and who is signed in at the screen could not
    /// be told in time: the console lookup gave no answer within its wait (a
    /// stopped or hung logind; Windows' session manager with no processor
    /// time, #3471), or failed. Not confirmed, so neither a person to record
    /// as nor nobody: a start is refused, and a running UNATTENDED recording
    /// stops as it does when someone signs in. A retry asks again.
    NotKnownYet,
}

impl Refusal {
    /// The sentence a client shows (the state's `unavailable_reason`, a
    /// refused start).
    pub fn message(self) -> &'static str {
        match self {
            Self::NoConsoleUser if cfg!(windows) => {
                "this device service runs as SYSTEM and nobody is signed in at its screen: a \
                 recording is made as the person signed in at the device, so there is no one to \
                 record as"
            }
            Self::NoConsoleUser => {
                "this device service runs as root and nobody is signed in at its screen (a \
                 graphical session): a recording is made as the person signed in at the device, \
                 so there is no one to record as"
            }
            Self::LoginScreen if cfg!(windows) => {
                "this device is at its sign-in screen: nobody is signed in to record as, and \
                 someone may be standing at the screen where nothing could say it is being \
                 recorded"
            }
            Self::LoginScreen => {
                "this device shows a screen nobody is signed in to (its login screen, or a \
                 display with no session): someone may be standing at it, nothing on it could say \
                 it is being recorded, and a recording is made as the person signed in"
            }
            Self::RootDaemon => {
                "this device service runs as root, which cannot see the screen on macOS: \
                 recordings are made by its GUI worker, in your own session \
                 (`macos_supervise_gui_worker`), or by `roomlerd record` run in your session"
            }
            Self::SwitchedOff => {
                "recording is switched off on this device (ROOMLERD_RECORDING=0 in the \
                 service's environment)"
            }
            // The files and the person socket's words for the same cause
            // (#3711, #3796): one sentence for one cause.
            Self::NotKnownYet => tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN,
        }
    }
}

/// `ROOMLERD_RECORDING` switches recording off with `0`, `false`, `off` or
/// `no`, in any case. Anything else, unset included, leaves it on: a
/// misspelt value must not quietly disable a feature someone relies on, and
/// the gates that keep it closed by default are elsewhere.
pub fn switched_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// What the decision reads. Split out so its table is a unit test on every
/// platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub windows: bool,
    /// Linux: a root daemon can launch the recorder in the signed-in
    /// person's session.
    pub linux: bool,
    /// SYSTEM on Windows, root on unix.
    pub service_account: bool,
    /// (Windows) this process's integrity is above medium.
    pub above_medium: bool,
    /// (Windows, SYSTEM only) the console session, when a person is signed in
    /// there and their token can be had.
    pub console_session: Option<u32>,
    /// (Linux, root only) the uid signed in at the active graphical session:
    /// a person's, never a display manager's greeter.
    pub console_uid: Option<u32>,
    /// #3830 — (Linux root and, since #3471, Windows SYSTEM) who is at the
    /// screen could not be told in time: the console lookup gave no answer
    /// within its wait, or failed. Not confirmed, so neither a person to
    /// record as nor nobody.
    pub not_known_yet: bool,
    /// (SYSTEM or root only, when nobody the recorder can run as is signed
    /// in) a screen is showing anyway: on Windows always (the console's
    /// sign-in screen); on Linux an active graphical session that is not a
    /// person's (a display manager's greeter, root's own desktop), or a
    /// display or scanout the recorder could reach with no session for it,
    /// never the host's own virtual desktop (`unix::shows_a_screen`). FR-85
    /// decision 6: someone may be standing at it.
    pub login_screen: bool,
}

/// The identity rule, as a table.
pub fn decide_from(f: Facts) -> Result<Identity, Refusal> {
    if f.service_account {
        if f.windows {
            return match f.console_session {
                Some(session) => Ok(Identity::ConsoleUser { session }),
                // #3471 — as on Linux, below.
                None if f.not_known_yet => Err(Refusal::NotKnownYet),
                None if f.login_screen => Err(Refusal::LoginScreen),
                None => Err(Refusal::NoConsoleUser),
            };
        }
        if f.linux {
            return match f.console_uid {
                Some(uid) => Ok(Identity::SessionUser { uid }),
                // #3830 — ahead of the login screen and of "nobody": an
                // answer not had in time is read as neither.
                None if f.not_known_yet => Err(Refusal::NotKnownYet),
                None if f.login_screen => Err(Refusal::LoginScreen),
                None => Err(Refusal::NoConsoleUser),
            };
        }
        return Err(Refusal::RootDaemon);
    }
    if f.windows && f.above_medium {
        return Ok(Identity::RestrictedCopy);
    }
    Ok(Identity::Inherit)
}

/// Who a recorder launched now would run as, or why none can be: decided from
/// what the process is and, for a service, from who the console lookup says is
/// at the screen ([`console`]). Anyone else records as themselves, or as a
/// restricted copy, and asks nobody.
///
/// #3471 — one body for the daemon's own, [`HERE`], and for the tests' service
/// whose console lookup is stood in: what they drive is what the daemon runs.
pub(crate) struct Decider {
    /// What the process is, all but who is at the screen.
    facts: fn() -> Facts,
    /// (Linux) What the recorder could capture with nobody signed in.
    #[cfg(target_os = "linux")]
    reach: fn() -> unix::Reach,
    #[cfg(any(target_os = "linux", windows))]
    console: &'static console::Console,
}

/// This process's.
pub(crate) static HERE: Decider = Decider {
    facts: base_facts,
    #[cfg(target_os = "linux")]
    reach: unix::Reach::of_this_process,
    #[cfg(any(target_os = "linux", windows))]
    console: &console::HERE,
};

impl Decider {
    /// #3830 — the facts, never waiting on the system. On a Linux system
    /// install and, since #3471, for a Windows service, who is at the screen is
    /// the console lookup's last answer, however old, and a lookup starts off
    /// the async runtime when that answer is older than its window
    /// ([`console::Console::now`]). For what is SHOWN: the state's `available`,
    /// and what the device advertises.
    fn facts_now(&self) -> Facts {
        let f = (self.facts)();
        #[cfg(any(target_os = "linux", windows))]
        if f.service_account {
            return self.seen(f, self.console.now());
        }
        f
    }

    /// From what is known NOW ([`Self::facts_now`]): never a wait. For what is
    /// SHOWN.
    pub(crate) fn decide_now(&self) -> Result<Identity, Refusal> {
        decide_from(self.facts_now())
    }

    /// For what is DECIDED (a local start, the folder, acting as the person).
    ///
    /// #3830, #3471 — for a service, who is signed in is asked off the async
    /// runtime and waited for [`console::CONSOLE_LOOKUP_WAIT`] at most
    /// ([`console::Console::decided`]). No answer in that time is
    /// [`Refusal::NotKnownYet`].
    pub(crate) async fn decide(&self) -> Result<Identity, Refusal> {
        let f = (self.facts)();
        #[cfg(any(target_os = "linux", windows))]
        if f.service_account {
            return decide_from(self.seen(f, self.console.decided().await));
        }
        decide_from(f)
    }

    /// [`Self::decide`], asking the system afresh who is signed in (P1f): the
    /// launch-time re-check of an unattended start and the watch over a running
    /// one must see a sign-in the moment it happens, never a cached "nobody".
    ///
    /// #3830 — never on an async worker. Only a lookup that began after this
    /// call answers, through the console's one lookup in flight,
    /// [`console::CONSOLE_LOOKUP_WAIT`] at most. No answer in time, or one that
    /// cannot be had, is [`Refusal::NotKnownYet`]: not confirmed, never
    /// "nobody".
    pub(crate) async fn decide_fresh(&self) -> Result<Identity, Refusal> {
        let f = (self.facts)();
        #[cfg(any(target_os = "linux", windows))]
        if f.service_account {
            return decide_from(self.seen(f, self.console.fresh().await));
        }
        decide_from(f)
    }

    /// #3830 — for a service (a Linux system install, a Windows one since
    /// #3471), start the console lookup now, off the async runtime, so the
    /// first status already has an answer. Never waits; nothing elsewhere.
    pub(crate) fn prime(&self) {
        #[cfg(any(target_os = "linux", windows))]
        if (self.facts)().service_account {
            let _ = self.console.now();
        }
    }

    #[cfg(target_os = "linux")]
    fn seen(&self, f: Facts, seat: console::Seat) -> Facts {
        seen(f, seat, (self.reach)())
    }

    #[cfg(windows)]
    fn seen(&self, f: Facts, seat: console::Seat) -> Facts {
        seen(f, seat)
    }

    /// (Tests) A service on this platform, whatever this test process is, whose
    /// console lookup is `lookup`: what the system is asked with is stood in,
    /// and everything above it is the daemon's own. On Linux a root daemon with
    /// no display or scanout of its own. `wait`: how long a caller that must
    /// have an answer waits for it ([`console::CONSOLE_LOOKUP_WAIT`] in the
    /// daemon). A manager is given one by
    /// `RecordingManager::with_console_stand_in`.
    #[cfg(all(test, any(target_os = "linux", windows)))]
    pub(crate) fn service_over(
        lookup: impl Fn() -> console::Seat + Send + Sync + 'static,
        wait: std::time::Duration,
    ) -> &'static Self {
        Box::leak(Box::new(Self {
            facts: || Facts::unseen(true, cfg!(windows)),
            #[cfg(target_os = "linux")]
            reach: unix::Reach::default,
            console: console::Console::over(lookup, wait),
        }))
    }
}

/// [`Decider::decide`] for this process, for the recorder's own tests
/// (`tests/recorder.rs`): the daemon's manager asks [`HERE`] itself.
pub async fn decide() -> Result<Identity, Refusal> {
    HERE.decide().await
}

impl Facts {
    /// What a process on this platform is, all but who is at the screen, which
    /// only the console lookup says ([`console`]).
    ///
    /// ⚠️ #3471 — for a service that is NOT KNOWN YET, until what the lookup
    /// said is filled in (`Decider::seen`). Decided on as they stand these
    /// facts refuse. With nothing said of the seat they would read as "nobody,
    /// and no screen anyone could be at", which lets a remote recording run
    /// unattended, whoever is signed in.
    fn unseen(service_account: bool, above_medium: bool) -> Self {
        Self {
            windows: cfg!(windows),
            linux: cfg!(target_os = "linux"),
            service_account,
            above_medium,
            console_session: None,
            console_uid: None,
            not_known_yet: service_account,
            login_screen: false,
        }
    }
}

/// [`Facts::unseen`] of this process: reads its own token or uid and asks no
/// other process.
fn base_facts() -> Facts {
    #[cfg(windows)]
    {
        Facts::unseen(
            crate::win_identity::process_is_local_system(),
            win::own_integrity_rid().is_none_or(|rid| rid > win::MEDIUM_RID),
        )
    }
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` reads the caller's own credentials; it cannot
        // fail.
        Facts::unseen(unsafe { libc::geteuid() } == 0, false)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Facts::unseen(true, false)
    }
}

/// (Linux) A root daemon's facts `f`, with who the console lookup says is at
/// the screen. Only a root daemon asks: anyone else records as themselves.
#[cfg(target_os = "linux")]
fn seen(f: Facts, seat: console::Seat, reach: unix::Reach) -> Facts {
    Facts {
        console_uid: seat.person(),
        not_known_yet: seat == console::Seat::NotKnownYet,
        // A greeter, or a screen the recorder could reach with no session
        // registered for it; never the host's own virtual desktop, which only
        // a remote controller ever sees (`unix::shows_a_screen`).
        login_screen: unix::shows_a_screen(seat, reach),
        ..f
    }
}

/// #3471 — (Windows) A service's facts `f`, with who the console lookup says
/// is signed in at the console. Only a service asks: anyone else records as
/// themselves, or as a restricted copy.
#[cfg(windows)]
fn seen(f: Facts, seat: console::Seat) -> Facts {
    Facts {
        console_session: seat.person(),
        not_known_yet: seat == console::Seat::NotKnownYet,
        // With nobody signed in, the console shows the sign-in screen: a
        // Windows device always has one (a headless server's console session
        // included). So a Windows service is refused, never unattended.
        login_screen: seat.person().is_none(),
        ..f
    }
}

/// What `roomlerd record --whoami` prints: the identity a recorder actually
/// got, for the tests and for a field question ("what does it run as here?").
pub fn describe_self() -> serde_json::Value {
    #[cfg(windows)]
    {
        serde_json::json!({
            "user": win::own_user_sid(),
            "integrity_rid": win::own_integrity_rid(),
            "admin_enabled": win::admin_group_enabled(),
            "system": crate::win_identity::process_is_local_system(),
        })
    }
    #[cfg(unix)]
    {
        // SAFETY: all read the caller's own credentials; they cannot fail.
        let (uid, euid, gid) = unsafe { (libc::getuid(), libc::geteuid(), libc::getgid()) };
        serde_json::json!({ "uid": uid, "euid": euid, "gid": gid, "groups": own_groups() })
    }
    #[cfg(not(any(windows, unix)))]
    {
        serde_json::json!({})
    }
}

/// A launched recorder: its pipes and its process.
pub struct Launched {
    pub stdin: Option<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>,
    pub stdout: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    pub child: Child,
}

/// The recorder's process, however it was launched.
pub enum Child {
    Tokio(Box<tokio::process::Child>),
    #[cfg(windows)]
    Win(std::sync::Arc<crate::win_service::supervisor::OwnedProcess>),
    /// FR-97 P2f-2 — started as its own responsible process
    /// ([`crate::macos_spawn`]), so reaped here by pid.
    #[cfg(target_os = "macos")]
    Disclaimed(DisclaimedChild),
}

/// FR-97 P2f-2 — a recorder `posix_spawn`ed by pid, which nothing else reaps.
#[cfg(target_os = "macos")]
pub struct DisclaimedChild {
    pid: libc::pid_t,
    reaped: bool,
}

#[cfg(target_os = "macos")]
impl DisclaimedChild {
    async fn wait(&mut self) {
        while !self.reaped {
            if crate::macos_spawn::try_reap(self.pid) {
                self.reaped = true;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    fn kill(&mut self) {
        if !self.reaped {
            // SAFETY: a signal to our own child, not yet reaped, so the pid is
            // still the one we started.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for DisclaimedChild {
    fn drop(&mut self) {
        if !self.reaped {
            // Nothing else reaps it, so wait for it off-thread rather than
            // leave a zombie behind every recording.
            let pid = self.pid;
            std::thread::spawn(move || {
                let mut status = 0;
                // SAFETY: a blocking waitpid on our own child.
                unsafe { libc::waitpid(pid, &mut status, 0) };
            });
        }
    }
}

impl Child {
    /// Wait for the process to exit. Cancel-safe: dropping the future leaves
    /// the process alone.
    pub async fn wait(&mut self) {
        match self {
            Self::Tokio(c) => {
                let _ = c.wait().await;
            }
            #[cfg(windows)]
            // Polled rather than a blocking wait, so a caller's timeout never
            // strands a pool thread waiting on a recorder that outlives it.
            Self::Win(p) => loop {
                match p.try_wait() {
                    Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    _ => return,
                }
            },
            #[cfg(target_os = "macos")]
            Self::Disclaimed(c) => c.wait().await,
        }
    }

    /// Kill the process (a recorder that missed its start deadline).
    pub fn start_kill(&mut self) {
        match self {
            Self::Tokio(c) => {
                let _ = c.start_kill();
            }
            #[cfg(windows)]
            Self::Win(p) => p.terminate(),
            #[cfg(target_os = "macos")]
            Self::Disclaimed(c) => c.kill(),
        }
    }
}

/// FR-97 P2f-2 — whether this process starts its recorders as their own
/// responsible process. True on a supervised Mac's GUI worker, whose own
/// responsible process is the root daemon (macOS never asks the person about
/// a microphone for root), where the private call exists, unless
/// `ROOMLERD_RECORDER_DISCLAIM=0`. The manager reads the same answer, so a
/// recorder that still answers to root is told to refuse the microphone.
pub fn recorder_owns_its_permissions() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::supervision::current() == Some(crate::supervision::Supervision::MacosSupervisor)
            && tunnel_core::env::flag("RECORDER_DISCLAIM", true)
            && crate::macos_spawn::available()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Launch `exe args` as `identity`, with `env` added to its environment,
/// stdin and stdout piped.
pub fn spawn(
    identity: Identity,
    exe: &Path,
    args: &[OsString],
    env: &[(String, String)],
) -> std::io::Result<Launched> {
    match identity {
        // P1f — the unattended recorder is the daemon itself; `--out` points
        // it at the daemon's own locked folder.
        Identity::Inherit | Identity::Unattended => spawn_inherit(exe, args, env),
        #[cfg(windows)]
        Identity::RestrictedCopy | Identity::ConsoleUser { .. } => {
            win::spawn_as(identity, exe, args, env)
        }
        #[cfg(target_os = "linux")]
        Identity::SessionUser { uid } => unix::spawn_session_user(uid, exe, args, env),
        // Windows' identities off Windows, Linux's off Linux.
        _ => Err(std::io::Error::other(
            "that identity is not one this platform launches",
        )),
    }
}

fn spawn_inherit(
    exe: &Path,
    args: &[OsString],
    env: &[(String, String)],
) -> std::io::Result<Launched> {
    #[cfg(target_os = "macos")]
    if recorder_owns_its_permissions() {
        return spawn_disclaimed(exe, args, env);
    }
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(windows)]
    let _kept = kept_for_the_start(exe)?;
    launch_piped(cmd)
}

/// `exe` kept open for the recorder's start, which then waits for no other
/// program that has it open. One that has not let go of it in time is an
/// error: no recorder is started, and the recording says so.
#[cfg(windows)]
fn kept_for_the_start(exe: &Path) -> std::io::Result<roomler_node_core::no_wait::Kept> {
    use roomler_node_core::no_wait::{Deadline, Use, keep};
    keep(
        exe,
        Use::Start,
        Deadline::after(crate::post_install::HELD_WAIT),
    )
}

/// FR-97 P2f-2 — `exe args` as its own responsible process, with the same
/// pipes [`launch_piped`] gives (stdin and stdout piped, stderr inherited).
#[cfg(target_os = "macos")]
fn spawn_disclaimed(
    exe: &Path,
    args: &[OsString],
    env: &[(String, String)],
) -> std::io::Result<Launched> {
    let s = crate::macos_spawn::spawn_disclaimed(exe, args, env)?;
    // Own the pid first, so a failure below still kills and reaps it.
    let mut child = DisclaimedChild {
        pid: s.pid,
        reaped: false,
    };
    let pipes = tokio::net::unix::pipe::Sender::from_owned_fd(s.stdin).and_then(|stdin| {
        tokio::net::unix::pipe::Receiver::from_owned_fd(s.stdout).map(|stdout| (stdin, stdout))
    });
    let (stdin, stdout) = match pipes {
        Ok(p) => p,
        Err(e) => {
            child.kill();
            return Err(e);
        }
    };
    tracing::info!(
        pid = s.pid,
        "recording: the recorder is its own responsible process (FR-97 P2f-2)"
    );
    Ok(Launched {
        stdin: Some(Box::new(stdin)),
        stdout: Box::new(stdout),
        child: Child::Disclaimed(child),
    })
}

/// Start `cmd` with stdin and stdout piped (stderr into the daemon's own).
fn launch_piped(mut cmd: tokio::process::Command) -> std::io::Result<Launched> {
    use std::process::Stdio;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(false);
    // The recorder keeps its stdio and nothing else of the daemon's.
    #[cfg(unix)]
    tunnel_core::child::inherit_only_stdio_async(&mut cmd);
    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncWrite + Send + Unpin>);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("the recorder has no stdout"))?;
    Ok(Launched {
        stdin,
        stdout: Box::new(stdout),
        child: Child::Tokio(Box::new(child)),
    })
}

/// Run `f` on THIS thread as `identity`, then return to this process's own.
/// Blocking work only: the caller is on a blocking thread (`spawn_blocking`),
/// never an async worker, because the identity belongs to the thread.
///
/// `Inherit` just runs `f`.
pub fn as_identity<R>(identity: Identity, f: impl FnOnce() -> R) -> Result<R, String> {
    match identity {
        Identity::Inherit | Identity::Unattended => Ok(f()),
        #[cfg(windows)]
        Identity::RestrictedCopy | Identity::ConsoleUser { .. } => {
            let token = win::token_for(identity)?;
            let _as_them = win::Impersonating::begin(&token)?;
            Ok(f())
        }
        #[cfg(target_os = "linux")]
        Identity::SessionUser { uid } => {
            let account = unix::Account::by_uid(uid)?;
            let _as_them = unix::FsIdentity::begin(&account)?;
            Ok(f())
        }
        _ => Err("that identity is not one this platform takes on".into()),
    }
}

/// #3830, #3471 — who is at the screen, asked of the system without ever holding
/// up the daemon: a root daemon on Linux asks logind, a Windows service the
/// session manager. Either can take seconds, and an async worker that waits for
/// it stops every timer and socket of the daemon.
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod console {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    use super::unix::look;
    #[cfg(windows)]
    use super::win::look;
    use crate::one_in_flight::{Asked, Remembered};

    /// How long an answer to "who is signed in" is reused. The Recordings
    /// view polls the state every second while a recording runs, and on Linux
    /// each lookup is several `loginctl` processes. #3830 — a sign-in or a
    /// sign-out shows one poll after this: what is SHOWN is the last answer,
    /// and that poll starts the next lookup.
    pub(crate) const CONSOLE_TTL: Duration = Duration::from_secs(5);

    /// #3830 — how long what is DECIDED, and P1f's fresh checks, wait for the
    /// console lookup. logind's own D-Bus timeout is 25 s, and every
    /// `loginctl` waits it out; Windows' call has no timeout at all (#3471). A
    /// healthy walk is a few `loginctl` processes, a healthy call a few
    /// milliseconds: far less than half of this, and half is what one lookup in
    /// flight needs to answer every caller (`one_in_flight`'s cost). No answer
    /// in this time is [`Seat::NotKnownYet`].
    pub(crate) const CONSOLE_LOOKUP_WAIT: Duration = Duration::from_secs(3);

    /// #3471 — a lookup that took longer than this is slow, and the log says so.
    const SLOW: Duration = Duration::from_secs(1);

    /// One that took no longer than this is quick again. Between the two nothing
    /// is said, so that a system at the edge of [`SLOW`] is not a line for every
    /// lookup.
    const QUICK: Duration = Duration::from_millis(500);

    /// A lookup that is out this long is a line in the log while it runs: one
    /// that hangs never ends, and [`SLOW`]'s line comes at the end.
    const OUT_LONG: Duration = Duration::from_secs(10);

    /// Who is at the screen.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Seat {
        /// A person is signed in: record as them. Linux: their uid
        /// (`Class=user`, not root). Windows: the console session they are
        /// signed in at.
        Person(u32),
        /// Nobody can be recorded as, and someone may be at the screen. Linux:
        /// a graphical session is active that is a display manager's greeter
        /// at the login screen, or root's own desktop (the recorder never runs
        /// as root). Windows: nobody is signed in at the console, which then
        /// shows the sign-in screen.
        NoPerson,
        /// (Linux) logind lists no active graphical session. NOT proof that
        /// nobody is at a screen: a display the daemon's environment names, or
        /// the physical scanout, can still be one (`unix::shows_a_screen`).
        #[cfg(target_os = "linux")]
        Empty,
        /// (Linux) logind could not be asked (no `loginctl`, or it failed).
        /// Never read as [`Seat::Empty`]'s "no session".
        #[cfg(target_os = "linux")]
        Unknown,
        /// #3830 — no answer in time: the console lookup gave none within
        /// [`CONSOLE_LOOKUP_WAIT`] (a stopped or hung logind; a session manager
        /// with no processor time), or our lookup could not run. On Windows
        /// also a call that failed (#3471). Not confirmed, so never a person
        /// and never "no session". Unlike `Unknown`, which with nothing the
        /// recorder could reach still lets a remote recording run unattended,
        /// it lets nothing run: someone may have signed in meanwhile.
        NotKnownYet,
    }

    impl Seat {
        /// Who to record as, when there is someone: a uid on Linux, a console
        /// session on Windows.
        pub(crate) fn person(self) -> Option<u32> {
            match self {
                Self::Person(who) => Some(who),
                _ => None,
            }
        }
    }

    /// What one lookup runs, on its own thread.
    type Look = &'static (dyn Fn() -> Seat + Send + Sync);

    /// #3830 — who is at the screen: the last answer, and the one lookup in
    /// flight, on a thread of its own. No lock is held across a lookup, and
    /// none runs on an async worker. A system that does not answer holds this
    /// one thread, however many ask.
    pub(crate) struct Console {
        last: Remembered<Seat>,
        look: Look,
        /// How long a caller that must have an answer waits for one.
        wait: Duration,
        pace: Pace,
    }

    /// This process's.
    pub(super) static HERE: Console = Console::new("console-lookup", CONSOLE_LOOKUP_WAIT, &look);

    impl Console {
        const fn new(thread_name: &'static str, wait: Duration, look: Look) -> Self {
            Self {
                last: Remembered::new(thread_name, CONSOLE_TTL),
                look,
                wait,
                pace: Pace::new(),
            }
        }

        /// (Tests) One whose lookup is `lookup`, for the rest of the test
        /// binary's life.
        #[cfg(test)]
        pub(super) fn over(
            lookup: impl Fn() -> Seat + Send + Sync + 'static,
            wait: Duration,
        ) -> &'static Self {
            let look: Look = Box::leak(Box::new(lookup));
            Box::leak(Box::new(Self::new("console-test", wait, look)))
        }

        /// One lookup, on its own thread.
        fn lookup(&'static self) -> impl FnOnce() -> Seat + Send + 'static {
            move || {
                self.pace.begins();
                let began = std::time::Instant::now();
                let seat = (self.look)();
                say(self.pace.ended(began.elapsed()));
                seat
            }
        }

        /// Whoever asks says it of a lookup that does not end: its own thread
        /// cannot.
        fn say_if_out_long(&self) {
            if let Some(out) = self.last.out_for() {
                say(self.pace.still_out(out));
            }
        }

        /// For what is SHOWN, never waiting: the lookup's last answer, however
        /// old, with a lookup started when it is past [`CONSOLE_TTL`].
        /// [`Seat::NotKnownYet`] before the first answer.
        pub(super) fn now(&'static self) -> Seat {
            self.say_if_out_long();
            remembered(self.last.now(self.lookup()))
        }

        /// For what is DECIDED. On Linux an answer at most [`CONSOLE_TTL`] old,
        /// or else [`Self::fresh`]'s: a lookup there is several processes. On
        /// Windows always [`Self::fresh`]'s: it is one call, and a person who
        /// signed out or switched away since the last answer must not be the
        /// one a recording starts as.
        pub(super) async fn decided(&'static self) -> Seat {
            #[cfg(target_os = "linux")]
            {
                self.say_if_out_long();
                answered(self.last.current(self.wait, self.lookup()).await, self.wait)
            }
            #[cfg(windows)]
            {
                self.fresh().await
            }
        }

        /// Asked of the system now: only a lookup that began after this call
        /// answers it, waited for [`Self::wait`] at most.
        ///
        /// ⚠️ P1f's guards ask fresh: the re-check before an unattended
        /// recorder launches, and the watch while one runs. A cached "nobody"
        /// read twice within a few milliseconds is ONE observation, so a person
        /// who signed in inside the window would be recorded with no banner
        /// (found in review: the re-check was a no-op on the cache). #3830 —
        /// and an answer not had in time is [`Seat::NotKnownYet`], never the
        /// cached one.
        pub(super) async fn fresh(&'static self) -> Seat {
            self.say_if_out_long();
            answered(self.last.fresh(self.wait, self.lookup()).await, self.wait)
        }
    }

    /// #3471 — how quickly the system tells who is at the screen, for the log:
    /// one line when that becomes slow, one when it is quick again, and one for
    /// a lookup that is out over [`OUT_LONG`]. Never one for each lookup: the
    /// tray alone asks every few seconds.
    struct Pace {
        /// The log's last word is that it is slow.
        slow: AtomicBool,
        /// The lookup running now was said to be out long.
        said_out: AtomicBool,
    }

    /// What there is to say.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Line {
        Slow { took: Duration },
        QuickAgain { took: Duration },
        OutLong { out: Duration },
    }

    impl Pace {
        const fn new() -> Self {
            Self {
                slow: AtomicBool::new(false),
                said_out: AtomicBool::new(false),
            }
        }

        fn begins(&self) {
            self.said_out.store(false, Ordering::Relaxed);
        }

        /// A lookup ended after `took`.
        fn ended(&self, took: Duration) -> Option<Line> {
            if took > SLOW {
                let said = self.slow.swap(true, Ordering::Relaxed);
                (!said).then_some(Line::Slow { took })
            } else if took <= QUICK {
                let was_slow = self.slow.swap(false, Ordering::Relaxed);
                was_slow.then_some(Line::QuickAgain { took })
            } else {
                None
            }
        }

        /// The lookup running now has been out for `out`.
        fn still_out(&self, out: Duration) -> Option<Line> {
            let say = out > OUT_LONG && !self.said_out.swap(true, Ordering::Relaxed);
            say.then_some(Line::OutLong { out })
        }
    }

    /// Who the lookup asks.
    const ASKED: &str = if cfg!(windows) { "Windows" } else { "logind" };

    fn say(line: Option<Line>) {
        let ms = |d: Duration| d.as_millis() as u64;
        match line {
            None => {}
            Some(Line::Slow { took }) => tracing::warn!(
                asked = ASKED,
                took_ms = ms(took),
                "recording: it took over 1 s to learn who is signed in at this computer's screen. \
                 A start of a recording, a list, a delete and a download wait for that, 3 s at \
                 most; the hello, the heartbeat and the tray's status do not. Not said again \
                 until it has been quick (#3471)"
            ),
            Some(Line::QuickAgain { took }) => tracing::info!(
                asked = ASKED,
                took_ms = ms(took),
                "recording: who is signed in at this computer's screen is quickly told again (#3471)"
            ),
            Some(Line::OutLong { out }) => tracing::warn!(
                asked = ASKED,
                out_ms = ms(out),
                "recording: the question who is signed in at this computer's screen has had no \
                 answer for over 10 s. Until it has one no recording starts here, and the \
                 person's recordings are not listed, deleted or downloaded (#3471)"
            ),
        }
    }

    /// What is shown before the first answer: not known yet.
    fn remembered(last: Option<Seat>) -> Seat {
        last.unwrap_or(Seat::NotKnownYet)
    }

    /// What a caller that waited `wait` takes from the lookup in flight.
    fn answered(asked: Asked<Seat>, wait: Duration) -> Seat {
        match asked {
            Asked::Answer(seat) => seat,
            Asked::Failed(why) => {
                tracing::warn!(
                    %why,
                    "recording: the console lookup failed — who is signed in is not confirmed"
                );
                Seat::NotKnownYet
            }
            Asked::OutOfTime => {
                tracing::warn!(
                    ?wait,
                    "recording: the console lookup gave no answer in time — who is signed in is not confirmed"
                );
                Seat::NotKnownYet
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::AtomicU32;

        /// A console whose lookup answers what `said` holds: a person's id, or
        /// 0 for [`Seat::NoPerson`].
        fn says(said: &'static AtomicU32) -> &'static Console {
            let look = move || match said.load(Ordering::SeqCst) {
                0 => Seat::NoPerson,
                who => Seat::Person(who),
            };
            Console::over(look, CONSOLE_LOOKUP_WAIT)
        }

        /// P1f's guards ask FRESH. Inside its window a cached "nobody" is
        /// still what is shown after someone signed in; a fresh ask goes to the
        /// system, sees them, and refreshes the cache. Red when the fresh ask
        /// takes the cache: the launch re-check and the running watch would
        /// read the same stale "nobody" and record the person with no banner.
        /// #3830 — through the console's own `Remembered`, as the daemon asks
        /// it.
        ///
        /// What is decided takes the cached answer on Linux, as ever. #3471 —
        /// on Windows it is asked afresh each time, as it was before the lookup
        /// left the async runtime.
        #[tokio::test]
        async fn a_fresh_ask_sees_a_sign_in_the_cache_would_hide() {
            static AT_THE_SCREEN: AtomicU32 = AtomicU32::new(0);
            let console = says(&AT_THE_SCREEN);
            assert_eq!(console.decided().await, Seat::NoPerson, "nobody signed in");

            AT_THE_SCREEN.store(1000, Ordering::SeqCst);
            assert_eq!(
                console.now(),
                Seat::NoPerson,
                "inside the window the cached answer is what is shown"
            );
            #[cfg(target_os = "linux")]
            assert_eq!(
                console.decided().await,
                Seat::NoPerson,
                "and what is decided on"
            );
            assert_eq!(console.fresh().await, Seat::Person(1000));
            assert_eq!(
                console.now(),
                Seat::Person(1000),
                "the fresh answer refreshed the cache"
            );

            AT_THE_SCREEN.store(0, Ordering::SeqCst);
            #[cfg(target_os = "linux")]
            assert_eq!(
                console.decided().await,
                Seat::Person(1000),
                "for what is decided too"
            );
            #[cfg(windows)]
            assert_eq!(
                console.decided().await,
                Seat::NoPerson,
                "a person who has signed out is not who a recording starts as"
            );
        }

        /// #3830 — what the console lookup's callers take when it gives no
        /// answer in time, or cannot run: not known yet, never a seat. What
        /// is shown before any answer is not known yet too.
        #[test]
        fn no_answer_in_time_is_not_known_yet() {
            let wait = CONSOLE_LOOKUP_WAIT;
            assert_eq!(answered(Asked::OutOfTime, wait), Seat::NotKnownYet);
            assert_eq!(
                answered(Asked::Failed("its thread did not start".into()), wait),
                Seat::NotKnownYet
            );
            assert_eq!(
                answered(Asked::Answer(Seat::NoPerson), wait),
                Seat::NoPerson
            );
            assert_eq!(remembered(None), Seat::NotKnownYet);
            assert_eq!(remembered(Some(Seat::NoPerson)), Seat::NoPerson);
        }

        /// #3471 — the log has one line when the system becomes slow to say who
        /// is there, one when it is quick again, and one for a lookup that hangs,
        /// however many lookups there are and however many ask meanwhile. Red
        /// with a line for every slow lookup: on the computer the issue is about
        /// that was some 14,000 a day, from the tray's poll alone.
        #[test]
        fn a_slow_console_lookup_is_a_line_when_it_begins_and_one_when_it_ends() {
            let ms = Duration::from_millis;
            let pace = Pace::new();
            assert_eq!(pace.ended(ms(3)), None, "a quick one: nothing to say");
            let (took, more) = (ms(1_200), ms(12_700));
            assert_eq!(pace.ended(took), Some(Line::Slow { took }));
            for _ in 0..20 {
                assert_eq!(pace.ended(took), None, "said already");
                assert_eq!(pace.ended(more), None, "said already");
                assert_eq!(pace.ended(ms(900)), None, "neither slow nor quick");
            }
            let took = ms(4);
            assert_eq!(pace.ended(took), Some(Line::QuickAgain { took }));
            assert_eq!(pace.ended(took), None, "said already");
            assert_eq!(
                pace.ended(more),
                Some(Line::Slow { took: more }),
                "slow once more"
            );

            // One that hangs: whoever asks meanwhile says it, once for each.
            for _ in 0..2 {
                pace.begins();
                assert_eq!(pace.still_out(ms(9_000)), None, "not long yet");
                let out = ms(10_050);
                assert_eq!(pace.still_out(out), Some(Line::OutLong { out }));
                assert_eq!(pace.still_out(ms(13_050)), None, "said already");
            }
        }

        #[test]
        fn only_a_person_is_someone_to_record_as() {
            assert_eq!(Seat::Person(1000).person(), Some(1000));
            assert_eq!(Seat::NoPerson.person(), None);
            #[cfg(target_os = "linux")]
            assert_eq!(Seat::Empty.person(), None);
            #[cfg(target_os = "linux")]
            assert_eq!(Seat::Unknown.person(), None);
            assert_eq!(Seat::NotKnownYet.person(), None);
        }
    }
}

#[cfg(windows)]
pub(crate) mod win {
    //! The Windows half: the restricted copy, the console user's token, the
    //! launch with a bounded handle list, and impersonation.

    use std::ffi::{OsStr, OsString, c_void};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{
        GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, GetLengthSid, ImpersonateLoggedOnUser,
        InitializeAcl, PSID, RevertToSelf, SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };

    use super::console::Seat;
    use super::{Child, Identity, Launched};
    use crate::win_service::supervisor::{self, OwnedProcess};
    // FR-90 P1i-2 — the token identity lives in `crate::win_token` now, which
    // every Windows build has (agent sessions use it too). These are the names
    // this module has always used.
    pub use crate::win_token::{
        MEDIUM_RID, Owned, admin_group_enabled, own_integrity_rid, own_user_sid,
        restricted_medium_copy,
    };
    use crate::win_token::{last_error, well_known_sid};
    use tunnel_core::localapi;

    /// The console lookup's look: the console session, when a person is signed
    /// in at it and their token can be had. SYSTEM only: `WTSQueryUserToken`
    /// needs `SeTcb`.
    ///
    /// ⚠️ #3471 — only the console lookup's own thread calls it. The call asks
    /// the session manager, a service of its own, and waits without a limit:
    /// on a computer whose processors belonged to other work it took 12.7 s.
    /// On an async worker that stops every timer of the daemon.
    pub(super) fn look() -> Seat {
        signed_in_at(
            localapi::own_session_id(),
            supervisor::active_console_session_id,
            supervisor::query_user_token,
        )
    }

    /// The pure half of [`look`]: who is signed in at the console, for a service
    /// that runs in session `own`. `console` reads which session is attached to
    /// the console, and `token` asks for the token of the person signed in to
    /// one. Nobody signed in to it is [`Seat::NoPerson`].
    ///
    /// ⚠️ A recording is decided for the session this service serves
    /// ([`localapi::screen_session`]): its own, or the console's for a service in
    /// session 0. A worker runs in the session it was started in, and the service
    /// host starts another where the console goes. So a console that is another
    /// session's, that is none (one is attaching or detaching), or that moved
    /// while the question was out, says nothing about who is at the screen this
    /// service shows: [`Seat::NotKnownYet`].
    ///
    /// ⚠️ So does a token that could not be had for any other reason than that
    /// nobody is there: never "nobody".
    pub(crate) fn signed_in_at<T>(
        own: Option<u32>,
        console: impl Fn() -> Option<u32>,
        token: impl FnOnce(u32) -> anyhow::Result<Option<T>>,
    ) -> Seat {
        let at = console();
        let Some(session) = at.filter(|_| localapi::screen_session(own, at) == at) else {
            tracing::debug!(
                ?own,
                console = ?at,
                "recording: the console is not the session this service serves"
            );
            return Seat::NotKnownYet;
        };
        let seat = match token(session) {
            Ok(Some(_)) => Seat::Person(session),
            Ok(None) => Seat::NoPerson,
            Err(e) => {
                tracing::debug!(%e, session, "recording: who is signed in at the console cannot be told");
                return Seat::NotKnownYet;
            }
        };
        let now = console();
        if now != at {
            tracing::debug!(
                session,
                ?now,
                "recording: the console moved while it was asked about"
            );
            return Seat::NotKnownYet;
        }
        seat
    }

    /// FR-85 P1f — lock `dir` to the service side: a PROTECTED DACL (nothing
    /// inherited from above, where `%PROGRAMDATA%` grants Users read and
    /// create) holding exactly SYSTEM and Administrators, both inherited by
    /// what the recorder creates inside. An unattended recording is a screen
    /// with nobody at it; only the machine's own side may read it back.
    pub(crate) fn lock_to_service_accounts(dir: &Path) -> Result<(), String> {
        use windows_sys::Win32::Security::{
            AddAccessAllowedAceEx, DACL_SECURITY_INFORMATION, InitializeSecurityDescriptor,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_DESCRIPTOR,
            SetFileSecurityW, SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
        };
        const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
        const OBJECT_AND_CONTAINER_INHERIT: u32 = 0x1 | 0x2;
        let mut system = well_known_sid(WinLocalSystemSid)?;
        let mut admins = well_known_sid(WinBuiltinAdministratorsSid)?;
        let (system, admins): (PSID, PSID) =
            (system.as_mut_ptr().cast(), admins.as_mut_ptr().cast());
        // SAFETY: both SIDs are valid; the ACL buffer is sized for exactly the
        // two ACEs and outlives every call that points at it, as does the
        // descriptor.
        unsafe {
            let size = std::mem::size_of::<ACL>() as u32
                + 2 * (std::mem::size_of::<ACCESS_ALLOWED_ACE>() as u32 - 4)
                + GetLengthSid(system)
                + GetLengthSid(admins);
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let acl = buf.as_mut_ptr() as *mut ACL;
            if InitializeAcl(acl, size, ACL_REVISION) == 0
                || AddAccessAllowedAceEx(
                    acl,
                    ACL_REVISION,
                    OBJECT_AND_CONTAINER_INHERIT,
                    GENERIC_ALL,
                    system,
                ) == 0
                || AddAccessAllowedAceEx(
                    acl,
                    ACL_REVISION,
                    OBJECT_AND_CONTAINER_INHERIT,
                    GENERIC_ALL,
                    admins,
                ) == 0
            {
                return Err(last_error("building the unattended folder's DACL"));
            }
            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let psd = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
            // The owner too, explicitly: an owner keeps WRITE_DAC whatever the
            // DACL says, so a folder that pre-existed with someone else's
            // ownership would otherwise stay theirs to reopen.
            if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION) == 0
                || SetSecurityDescriptorDacl(psd, 1, acl, 0) == 0
                || SetSecurityDescriptorOwner(psd, admins, 0) == 0
            {
                return Err(last_error("building the unattended folder's descriptor"));
            }
            let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
            if SetFileSecurityW(
                path.as_ptr(),
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                psd,
            ) == 0
            {
                return Err(last_error("locking the unattended folder"));
            }
        }
        Ok(())
    }

    /// A token for `identity`: ours restricted, or the console user's.
    pub enum Token {
        Mine(Owned),
        Theirs(supervisor::OwnedHandle),
    }

    impl Token {
        pub fn raw(&self) -> HANDLE {
            match self {
                Self::Mine(t) => t.raw(),
                Self::Theirs(t) => t.raw(),
            }
        }
    }

    pub fn token_for(identity: Identity) -> Result<Token, String> {
        match identity {
            Identity::RestrictedCopy => restricted_medium_copy().map(Token::Mine),
            Identity::ConsoleUser { session } => match supervisor::query_user_token(session) {
                Ok(Some(t)) => Ok(Token::Theirs(t)),
                Ok(None) => Err(format!(
                    "nobody is signed in at console session {session} any more"
                )),
                Err(e) => Err(format!("cannot obtain the console user's token: {e:#}")),
            },
            Identity::Inherit | Identity::Unattended => {
                Err("the daemon's own identity needs no token".into())
            }
            Identity::SessionUser { .. } => Err("a Linux identity has no Windows token".into()),
        }
    }

    /// This thread, impersonating a token until dropped.
    ///
    /// Not `Send`: an identity belongs to the thread that took it on.
    pub struct Impersonating(std::marker::PhantomData<*const ()>);

    impl Impersonating {
        pub fn begin(token: &Token) -> Result<Self, String> {
            // SAFETY: a live primary token with QUERY | DUPLICATE access.
            // Should impersonation be refused, Windows quietly gives the
            // thread an identification-level token instead, and every open
            // then fails: closed, never open.
            if unsafe { ImpersonateLoggedOnUser(token.raw()) } == 0 {
                return Err(last_error("ImpersonateLoggedOnUser"));
            }
            Ok(Self(std::marker::PhantomData))
        }
    }

    impl Drop for Impersonating {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation.
            if unsafe { RevertToSelf() } == 0 {
                // A pool thread left wearing someone else's identity would run
                // whatever it is handed next as the wrong account. There is no
                // safe way to continue; the service manager restarts us.
                std::process::abort();
            }
        }
    }

    /// Append one argument the way the child's own parser (the MSVC CRT
    /// rules, which Rust's `std::env::args` follows) reads it back — the
    /// algorithm `std::process::Command` uses. A display name or a folder is
    /// always ONE argument, whatever quotes or backslashes it holds.
    pub fn append_arg(cmd: &mut Vec<u16>, arg: &OsStr) {
        let quote = arg.is_empty()
            || arg
                .encode_wide()
                .any(|c| c == u16::from(b' ') || c == u16::from(b'\t'));
        if quote {
            cmd.push(u16::from(b'"'));
        }
        let mut backslashes = 0usize;
        for c in arg.encode_wide() {
            if c == u16::from(b'\\') {
                backslashes += 1;
            } else {
                if c == u16::from(b'"') {
                    // n backslashes before a quote become 2n + 1.
                    cmd.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes + 1));
                }
                backslashes = 0;
            }
            cmd.push(c);
        }
        if quote {
            // …and before the closing quote, 2n.
            cmd.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
            cmd.push(u16::from(b'"'));
        }
    }

    /// `"exe" arg arg…`, NUL-terminated.
    pub fn command_line(exe: &Path, args: &[OsString]) -> Vec<u16> {
        let mut cmd = Vec::new();
        // argv[0] follows simpler rules (no escapes), and a path holds no quote.
        cmd.push(u16::from(b'"'));
        cmd.extend(exe.as_os_str().encode_wide());
        cmd.push(u16::from(b'"'));
        for a in args {
            cmd.push(u16::from(b' '));
            append_arg(&mut cmd, a);
        }
        cmd.push(0);
        cmd
    }

    /// The pairs of a `CreateEnvironmentBlock` block.
    ///
    /// # Safety
    /// `block` must be a UTF-16, double-NUL-terminated environment block.
    unsafe fn parse_env_block(block: *const u16) -> Vec<(OsString, OsString)> {
        let mut out = Vec::new();
        let mut p = block;
        loop {
            let mut len = 0usize;
            // SAFETY: forwarded; each entry is NUL-terminated and the block
            // ends with an empty one.
            while unsafe { *p.add(len) } != 0 {
                len += 1;
            }
            if len == 0 {
                break;
            }
            // SAFETY: `len` u16s were just read from `p`.
            let entry = unsafe { std::slice::from_raw_parts(p, len) };
            // `=C:=C:\…` entries (the per-drive directories) start with `=`:
            // the name is up to the SECOND `=`.
            if let Some(eq) = entry.iter().skip(1).position(|c| *c == u16::from(b'=')) {
                let eq = eq + 1;
                out.push((
                    OsString::from_wide(&entry[..eq]),
                    OsString::from_wide(&entry[eq + 1..]),
                ));
            }
            // SAFETY: past this entry's NUL, still inside the block.
            p = unsafe { p.add(len + 1) };
        }
        out
    }

    /// A sorted, double-NUL-terminated block of `base` with `extra` on top
    /// (names compared case-insensitively, as Windows does).
    pub fn env_block(base: Vec<(OsString, OsString)>, extra: &[(String, String)]) -> Vec<u16> {
        let upper = |s: &OsStr| s.to_string_lossy().to_uppercase();
        let mut vars: Vec<(OsString, OsString)> = base
            .into_iter()
            .filter(|(k, _)| !extra.iter().any(|(e, _)| upper(k) == e.to_uppercase()))
            .collect();
        vars.extend(
            extra
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        vars.sort_by_key(|(k, _)| upper(k));
        let mut block = Vec::new();
        for (k, v) in vars {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    /// An anonymous pipe whose `child` end is inheritable and whose other end
    /// is not. Returns `(read, write)`.
    fn pipe(child_reads: bool) -> std::io::Result<(Owned, Owned)> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: TRUE,
        };
        let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: valid out-params; `sa` outlives the call.
        if unsafe { CreatePipe(&mut r, &mut w, &sa, 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let (r, w) = (Owned(r), Owned(w));
        // Ours must not leak into the child: a child holding our end of its
        // own stdout keeps the pipe open after it exits, and we never see EOF.
        let ours = if child_reads { &w } else { &r };
        // SAFETY: a live handle we own.
        if unsafe { SetHandleInformation(ours.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((r, w))
    }

    /// The recorder's stderr, into this daemon's log (a service has no
    /// stderr of its own to share with it).
    fn forward_stderr(read: Owned) {
        use std::io::BufRead;
        // SAFETY: the handle is ours; the File closes it.
        let file = unsafe { std::fs::File::from_raw_handle(read.into_raw()) };
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let line: String = line.chars().take(2048).collect();
            tracing::info!(target: "roomlerd::recorder", "{line}");
        }
    }

    /// Launch the recorder with a token: the bounded handle list, our end of
    /// each pipe kept back, the child's ends closed here the moment it has
    /// them.
    pub fn spawn_as(
        identity: Identity,
        exe: &Path,
        args: &[OsString],
        env: &[(String, String)],
    ) -> std::io::Result<Launched> {
        let token = token_for(identity).map_err(std::io::Error::other)?;
        // A console user's own environment (their PATH, USERPROFILE, APPDATA
        // — a SYSTEM daemon's are the wrong ones); a restricted copy is the
        // same user as us, so ours.
        let base = match identity {
            Identity::ConsoleUser { .. } => {
                let block = supervisor::EnvBlock::for_token(token.raw())
                    .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
                // SAFETY: CreateEnvironmentBlock's own block, alive here.
                unsafe { parse_env_block(block.raw as *const u16) }
            }
            _ => std::env::vars_os().collect(),
        };
        let env_w = env_block(base, env);

        let (in_r, in_w) = pipe(true)?;
        let (out_r, out_w) = pipe(false)?;
        let (err_r, err_w) = pipe(false)?;

        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = in_r.raw();
        si.StartupInfo.hStdOutput = out_w.raw();
        si.StartupInfo.hStdError = err_w.raw();

        // ⚠️ Inheritance must be ON for the std handles to reach the child,
        // and ON alone hands it EVERY inheritable handle in this daemon (other
        // children's pipes among them). The list makes it exactly these three.
        let mut inherit: Box<[HANDLE; 3]> = Box::new([in_r.raw(), out_w.raw(), err_w.raw()]);
        let mut bytes: usize = 0;
        // SAFETY: the sizing call is documented to fail with the size out.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut attr_buf = vec![0u8; bytes];
        let attrs = attr_buf.as_mut_ptr().cast();
        // SAFETY: the buffer is the size the sizing call asked for.
        if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &mut bytes) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        struct Attrs(*mut c_void);
        impl Drop for Attrs {
            fn drop(&mut self) {
                // SAFETY: initialised above, deleted once.
                unsafe { DeleteProcThreadAttributeList(self.0.cast()) };
            }
        }
        let _attrs = Attrs(attrs);
        // SAFETY: `inherit` outlives the CreateProcessAsUserW call below.
        if unsafe {
            UpdateProcThreadAttribute(
                attrs,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit.as_mut_ptr() as *const c_void,
                std::mem::size_of::<HANDLE>() * 3,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        si.lpAttributeList = attrs;

        // A console user's process belongs on the interactive desktop; a
        // restricted copy stays where this worker is.
        let mut desktop: Vec<u16> = OsStr::new("winsta0\\default")
            .encode_wide()
            .chain(Some(0))
            .collect();
        if matches!(identity, Identity::ConsoleUser { .. }) {
            si.StartupInfo.lpDesktop = desktop.as_mut_ptr();
        }

        let kept = super::kept_for_the_start(exe)?;
        let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut cmdline = command_line(exe, args);
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every buffer outlives the call; `app` names the program, so
        // the command line's first token is never searched for; the env block
        // is UTF-16 and double-NUL-terminated.
        let ok = unsafe {
            CreateProcessAsUserW(
                token.raw(),
                app.as_ptr(),
                cmdline.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                TRUE,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                env_w.as_ptr() as *const c_void,
                std::ptr::null(),
                &si.StartupInfo,
                &mut pi,
            )
        };
        let failed = std::io::Error::last_os_error();
        drop(kept);
        if ok == 0 {
            let e = failed;
            return Err(std::io::Error::new(
                e.kind(),
                format!("CreateProcessAsUserW: {e}"),
            ));
        }
        // The child has its ends; ours go now, or EOF never comes.
        drop((in_r, out_w, err_w));
        std::thread::Builder::new()
            .name("recorder-stderr".into())
            .spawn(move || forward_stderr(err_r))
            .ok();

        // SAFETY: the handles are ours; each File closes its own.
        let stdin = unsafe { std::fs::File::from_raw_handle(in_w.into_raw()) };
        // SAFETY: as above.
        let stdout = unsafe { std::fs::File::from_raw_handle(out_r.into_raw()) };
        Ok(Launched {
            stdin: Some(Box::new(tokio::fs::File::from_std(stdin))),
            stdout: Box::new(tokio::fs::File::from_std(stdout)),
            child: Child::Win(Arc::new(OwnedProcess::from_raw_parts(
                pi.hProcess,
                pi.hThread,
                pi.dwProcessId,
            ))),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::win_token::{integrity_rid, own_token, sid_string, token_info};
        use windows_sys::Win32::Security::{
            TOKEN_GROUPS, TOKEN_QUERY, TOKEN_USER, TokenGroups, TokenUser,
        };

        /// The quoting is checked against Windows's own parser: a controller's
        /// display name or a folder with quotes, backslashes or spaces stays
        /// ONE argument, and nothing in it can become another flag.
        #[test]
        fn every_argument_comes_back_whole() {
            use windows_sys::Win32::Foundation::LocalFree;
            use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
            let cases = [
                "plain",
                "",
                "two words",
                "tab\there",
                "\"",
                "\\",
                "trailing\\",
                "trailing space\\",
                "a\\\\\"b",
                "\\\\server\\share\\",
                "--remote-user-name=Ana \"--out C:\\Windows\" Maria",
                "\" --out C:\\Windows\\System32 \"",
                "Ведран Јовановић",
                "C:\\Users\\a b\\Videos\\Roomler",
            ];
            let args: Vec<OsString> = cases.iter().map(OsString::from).collect();
            let cmd = command_line(Path::new(r"C:\Program Files\Roomler\roomlerd.exe"), &args);
            let mut n = 0i32;
            // SAFETY: a NUL-terminated command line; the array is freed below.
            let argv = unsafe { CommandLineToArgvW(cmd.as_ptr(), &mut n) };
            assert!(!argv.is_null());
            let parsed: Vec<String> = (0..n as usize)
                .map(|i| {
                    // SAFETY: `argv` holds `n` NUL-terminated strings.
                    unsafe {
                        let p = *argv.add(i);
                        let len = (0..).take_while(|&j| *p.add(j) != 0).count();
                        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                    }
                })
                .collect();
            // SAFETY: the array CommandLineToArgvW allocated.
            unsafe { LocalFree(argv.cast()) };
            assert_eq!(parsed[0], r"C:\Program Files\Roomler\roomlerd.exe");
            assert_eq!(&parsed[1..], &cases[..]);
        }

        /// The token this thread acts with right now — its impersonation
        /// token when it has one — as text: user, integrity, every group
        /// with its attribute bits, every enabled privilege. For a failure
        /// that has to explain itself from a CI log.
        fn effective_token() -> String {
            use windows_sys::Win32::Security::{
                LUID_AND_ATTRIBUTES, LookupPrivilegeNameW, TOKEN_PRIVILEGES, TokenPrivileges,
            };
            use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
            let mut t: HANDLE = std::ptr::null_mut();
            // SAFETY: the pseudo-handle of this thread, a valid out-param.
            let (tok, impersonating) =
                if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut t) } != 0 {
                    (Owned::new(t), true)
                } else {
                    (own_token(TOKEN_QUERY), false)
                };
            let Some(tok) = tok else {
                return "no token".into();
            };
            let user = token_info(tok.raw(), TokenUser)
                // SAFETY: a TOKEN_USER whose SID lives in the buffer.
                .map(|b| sid_string(unsafe { (*(b.as_ptr() as *const TOKEN_USER)).User.Sid }));
            let groups = token_info(tok.raw(), TokenGroups).map(|b| {
                // SAFETY: a TOKEN_GROUPS whose array and SIDs live in `b`.
                unsafe {
                    let g = &*(b.as_ptr() as *const TOKEN_GROUPS);
                    std::slice::from_raw_parts(g.Groups.as_ptr(), g.GroupCount as usize)
                        .iter()
                        .map(|x| format!("{}:{:#x}", sid_string(x.Sid), x.Attributes))
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            });
            let privileges = token_info(tok.raw(), TokenPrivileges).map(|b| {
                // SAFETY: a TOKEN_PRIVILEGES whose array lives in `b`.
                let list: &[LUID_AND_ATTRIBUTES] = unsafe {
                    let p = &*(b.as_ptr() as *const TOKEN_PRIVILEGES);
                    std::slice::from_raw_parts(p.Privileges.as_ptr(), p.PrivilegeCount as usize)
                };
                list.iter()
                    .filter(|p| p.Attributes & 0x2 != 0) // SE_PRIVILEGE_ENABLED
                    .map(|p| {
                        let mut name = [0u16; 128];
                        let mut len = name.len() as u32;
                        // SAFETY: `name` holds `len` u16s.
                        let ok = unsafe {
                            LookupPrivilegeNameW(
                                std::ptr::null(),
                                &p.Luid,
                                name.as_mut_ptr(),
                                &mut len,
                            )
                        };
                        if ok != 0 {
                            String::from_utf16_lossy(&name[..len as usize])
                        } else {
                            format!("luid:{}", p.Luid.LowPart)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            format!(
                "impersonating={impersonating} user={user:?} il={:?} groups=[{}] enabled_privileges=[{}]",
                integrity_rid(tok.raw()),
                groups.unwrap_or_default(),
                privileges.unwrap_or_default(),
            )
        }

        /// Make `dir` a folder ONLY Administrators may touch: owned by them,
        /// one ACE, nothing inherited.
        ///
        /// ⚠️ Built with the Win32 security APIs, not `icacls /inheritance:r
        /// /grant:r`. On GitHub's Windows runner (the built-in Administrator,
        /// UAC off) a new folder under a parent with nothing inheritable
        /// takes the creating token's default DACL as EXPLICIT ACEs — SYSTEM,
        /// Administrators AND the user — so `/inheritance:r` removed nothing,
        /// the user kept Full Control, and the recorder's identity (the same
        /// user) was rightly allowed in. The cell went red for a folder that
        /// was never Administrators-only; this sets the whole descriptor.
        fn lock_to_administrators(dir: &Path) {
            use windows_sys::Win32::Security::{
                AddAccessAllowedAceEx, DACL_SECURITY_INFORMATION, InitializeSecurityDescriptor,
                OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
                SECURITY_DESCRIPTOR, SetFileSecurityW, SetSecurityDescriptorDacl,
                SetSecurityDescriptorOwner,
            };
            const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
            const OBJECT_AND_CONTAINER_INHERIT: u32 = 0x1 | 0x2;
            let mut admins = well_known_sid(WinBuiltinAdministratorsSid).unwrap();
            let sid: PSID = admins.as_mut_ptr().cast();
            // SAFETY: `admins` holds a valid SID; the buffers below are sized
            // for exactly one ACE and outlive every call that points at them.
            unsafe {
                let size = std::mem::size_of::<ACL>() as u32
                    + std::mem::size_of::<ACCESS_ALLOWED_ACE>() as u32
                    - 4
                    + GetLengthSid(sid);
                let mut acl_buf = vec![0u64; (size as usize).div_ceil(8)];
                let acl = acl_buf.as_mut_ptr() as *mut ACL;
                assert_ne!(InitializeAcl(acl, size, ACL_REVISION), 0);
                assert_ne!(
                    AddAccessAllowedAceEx(
                        acl,
                        ACL_REVISION,
                        OBJECT_AND_CONTAINER_INHERIT,
                        GENERIC_ALL,
                        sid
                    ),
                    0
                );
                let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
                let psd = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
                assert_ne!(
                    InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION),
                    0
                );
                assert_ne!(SetSecurityDescriptorDacl(psd, 1, acl, 0), 0);
                assert_ne!(SetSecurityDescriptorOwner(psd, sid, 0), 0);
                let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
                assert_ne!(
                    SetFileSecurityW(
                        path.as_ptr(),
                        OWNER_SECURITY_INFORMATION
                            | DACL_SECURITY_INFORMATION
                            | PROTECTED_DACL_SECURITY_INFORMATION,
                        psd,
                    ),
                    0,
                    "{}",
                    last_error("SetFileSecurityW")
                );
            }
        }

        /// The daemon's work in the person's folder gets only the person's
        /// rights: on an elevated run, a folder only Administrators may write
        /// to takes this process's write and refuses the same write made
        /// through `as_identity(RestrictedCopy, …)` — so a junction from the
        /// recordings folder to such a place reaches nothing. The thread is
        /// itself again afterwards.
        #[test]
        fn work_done_as_the_recorder_gets_only_the_recorders_rights() {
            if admin_group_enabled() != Some(true) {
                // The CI lane runs elevated on purpose; there, skipping
                // would pass without proving anything.
                assert!(
                    std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none(),
                    "this lane must run elevated for the refusal to be proven"
                );
                println!("not elevated: there is no higher right to withhold here");
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let locked = dir.path().join("administrators-only");
            std::fs::create_dir(&locked).unwrap();
            lock_to_administrators(&locked);

            let acl = std::process::Command::new("icacls")
                .arg(&locked)
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let outside_token = effective_token();

            std::fs::write(locked.join("as-the-daemon"), b"x")
                .expect("the elevated daemon may write there: the control");
            let (inside, inside_token, write) =
                super::super::as_identity(Identity::RestrictedCopy, || {
                    (
                        admin_group_enabled(),
                        effective_token(),
                        std::fs::write(locked.join("as-the-recorder"), b"x"),
                    )
                })
                .unwrap();
            println!(
                "the folder: {acl}\nthe daemon: {outside_token}\nas the recorder: {inside_token}"
            );
            assert_eq!(
                inside,
                Some(false),
                "the thread did not take the identity on"
            );
            assert!(
                write.is_err(),
                "work done as the recorder wrote into an Administrators-only folder.\n\
                 the folder: {acl}\nthe daemon: {outside_token}\nas the recorder: {inside_token}"
            );
            assert!(!locked.join("as-the-recorder").exists());
            assert_eq!(
                admin_group_enabled(),
                Some(true),
                "the thread is itself again"
            );
        }

        /// FR-85 P1f — the unattended folder is the service side's alone. A
        /// folder under the user's own temp dir (whose ACEs hand the user
        /// full control) is locked by `lock_to_service_accounts`; the
        /// elevated daemon still writes there, and a write made as the
        /// restricted copy (the person, admin deny-only) is refused. Red
        /// without the lock: the user's own ACE lets the copy in.
        #[test]
        fn the_unattended_folder_is_the_service_sides_alone() {
            if admin_group_enabled() != Some(true) {
                assert!(
                    std::env::var_os("ROOMLERD_TEST_REQUIRE_ELEVATED").is_none(),
                    "this lane must run elevated for the refusal to be proven"
                );
                println!("not elevated: there is no service side to keep a person out for");
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let locked = dir.path().join("unattended");
            std::fs::create_dir(&locked).unwrap();
            super::lock_to_service_accounts(&locked).expect("locking the folder");
            std::fs::write(locked.join("as-the-daemon"), b"x")
                .expect("the service side writes there: the control");
            let write = super::super::as_identity(Identity::RestrictedCopy, || {
                std::fs::write(locked.join("as-a-person"), b"x")
            })
            .unwrap();
            assert!(write.is_err(), "a person wrote into the unattended folder");
            assert!(!locked.join("as-a-person").exists());
        }

        /// #3471 — a recording is decided for the session this service serves: a
        /// worker's own, or the console's for a service in session 0. A console
        /// that is another session's, that is none, or that moved while the
        /// question was out is not known yet, whoever is signed in there: never
        /// a person, and never "nobody".
        #[test]
        fn a_recording_is_decided_for_the_session_this_service_serves() {
            use Seat::{NoPerson, NotKnownYet, Person};
            const SOMEONE: Option<()> = Some(());
            const NOBODY: Option<()> = None;
            // This service's session, the console before the question and after
            // it, and who is signed in to the session asked about.
            let cases = [
                ("its own", Some(3), Some(3), Some(3), SOMEONE, Person(3)),
                ("its own", Some(3), Some(3), Some(3), NOBODY, NoPerson),
                ("another's", Some(3), Some(5), Some(5), SOMEONE, NotKnownYet),
                ("another's", Some(3), Some(5), Some(5), NOBODY, NotKnownYet),
                ("none", Some(3), None, None, SOMEONE, NotKnownYet),
                ("moved", Some(3), Some(3), Some(5), SOMEONE, NotKnownYet),
                ("moved", Some(3), Some(3), Some(5), NOBODY, NotKnownYet),
                ("detached", Some(3), Some(3), None, SOMEONE, NotKnownYet),
                ("session 0", Some(0), Some(2), Some(2), SOMEONE, Person(2)),
                ("session 0", Some(0), Some(2), Some(2), NOBODY, NoPerson),
                ("session 0", Some(0), Some(2), Some(5), SOMEONE, NotKnownYet),
                ("session 0", Some(0), None, None, SOMEONE, NotKnownYet),
                ("own unread", None, Some(3), Some(3), SOMEONE, NotKnownYet),
            ];
            for case @ (_, own, before, after, who, decided) in cases {
                let asked = std::cell::Cell::new(None);
                let console = || if asked.get().is_some() { after } else { before };
                let seat = signed_in_at(own, console, |session| {
                    asked.set(Some(session));
                    Ok(who)
                });
                assert_eq!(seat, decided, "{case:?}");
                assert!(
                    asked.get().is_none_or(|s| own == Some(0) || own == Some(s)),
                    "asked about another session: {case:?}"
                );
            }
        }

        #[test]
        fn extra_variables_replace_their_namesake_whatever_its_case() {
            let base = vec![
                (OsString::from("Path"), OsString::from("C:\\x")),
                (
                    OsString::from("ROOMLERD_SYNTHETIC_FRAMES"),
                    OsString::from("0"),
                ),
                (OsString::from("=C:"), OsString::from("C:\\")),
            ];
            let block = env_block(base, &[("roomlerd_synthetic_frames".into(), "1".into())]);
            // SAFETY: `env_block` builds a double-NUL-terminated block.
            let back = unsafe { parse_env_block(block.as_ptr()) };
            let get = |k: &str| {
                back.iter()
                    .filter(|(n, _)| n.to_string_lossy().eq_ignore_ascii_case(k))
                    .map(|(_, v)| v.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(get("ROOMLERD_SYNTHETIC_FRAMES"), vec!["1".to_string()]);
            assert_eq!(get("PATH"), vec!["C:\\x".to_string()]);
            assert_eq!(get("=C:"), vec!["C:\\".to_string()]);
        }
    }
}

/// This thread's supplementary groups. It lives with the filesystem
/// identity it serves (FR-97 P3d moved both to `crate::fs_identity`).
#[cfg(unix)]
use crate::fs_identity::own_groups;

/// The Linux half: who is signed in at the screen, the launch into their
/// session, and this thread's filesystem identity.
#[cfg(target_os = "linux")]
pub(crate) mod unix {
    use std::ffi::OsString;
    use std::path::Path;

    use super::Launched;
    // The account and the thread's filesystem identity: shared with received
    // files since FR-97 P3d (`crate::fs_identity`).
    use super::console::Seat;
    #[cfg(test)]
    use crate::fs_identity::fsuid;
    pub(crate) use crate::fs_identity::{Account, FsIdentity};

    /// What a recorder launched as THIS daemon could capture. An unattended
    /// recorder inherits the daemon's environment, and the capture cascade
    /// opens whatever that names (`capture::open_for_recording`).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(crate) struct Reach {
        /// The daemon runs its own virtual desktop: only a remote controller
        /// ever sees that display.
        pub(crate) own_virtual_desktop: bool,
        /// The synthetic test source (a test build with it switched on).
        pub(crate) synthetic: bool,
        /// `DISPLAY` or `WAYLAND_DISPLAY` in the daemon's environment: a
        /// display logind may know nothing about.
        pub(crate) display: bool,
        /// DRM scanout capture is on: the physical screen, whatever runs on
        /// it (a text console, a kiosk, a greeter no session registers).
        pub(crate) drm: bool,
    }

    impl Reach {
        pub(crate) fn of_this_process() -> Self {
            Self {
                own_virtual_desktop: crate::virtual_desktop::requested(),
                synthetic: crate::capture::synthetic_frames_requested(),
                display: std::env::var_os("DISPLAY").is_some()
                    || std::env::var_os("WAYLAND_DISPLAY").is_some(),
                drm: cfg!(feature = "drm-capture") && tunnel_core::env::flag("DRM_CAPTURE", false),
            }
        }
    }

    /// FR-85 decision 6 — with nobody to record as, does a screen show that
    /// someone may be standing at? Then a recording is refused
    /// ([`super::Refusal::LoginScreen`]); only otherwise may the unattended
    /// exception apply.
    ///
    /// A greeter, or root's own desktop, is one. So is a seat logind reports
    /// empty, or cannot be asked about, whenever the recorder could still
    /// reach a real screen: a display named in the daemon's environment, or
    /// the scanout (found in review — "no logind session" is not "no
    /// screen"). The host's own virtual desktop and the synthetic source are
    /// no one's screen, whatever the seat says.
    ///
    /// #3830 — a seat not told in time always is: a person may have signed in
    /// at the real screen meanwhile, whatever the recorder could reach.
    pub(crate) fn shows_a_screen(seat: Seat, reach: Reach) -> bool {
        match seat {
            Seat::Person(_) => false,
            Seat::NotKnownYet => true,
            _ if reach.own_virtual_desktop || reach.synthetic => false,
            Seat::NoPerson => true,
            Seat::Empty | Seat::Unknown => reach.display || reach.drm,
        }
    }

    /// The lookup itself: who is at the active graphical session, from the
    /// `loginctl` walks. A person is a `Class=user` session, never a display
    /// manager's greeter, and uid 0 is no person: the recorder never runs as
    /// root.
    ///
    /// ⚠️ FR-85 decision 6: a greeter is NOT an empty seat. Both mean
    /// "nobody to record as", but only an empty one can mean nobody is
    /// looking ([`shows_a_screen`] decides, with what the recorder could
    /// reach).
    pub(super) fn look() -> Seat {
        let person = crate::companion::graphical_session_matching(None, true)
            .ok()
            .map(|s| s.uid);
        classify(person, any_graphical_session)
    }

    /// The pure half of [`look`]: `person` is the uid at the active
    /// `Class=user` session, if one is; `any_active` asks whether ANY
    /// graphical session is active (a greeter's included), and is asked only
    /// when no person was found. An `Err` from it is [`Seat::Unknown`].
    pub(super) fn classify(
        person: Option<u32>,
        any_active: impl FnOnce() -> anyhow::Result<bool>,
    ) -> Seat {
        match person {
            Some(uid) if uid != 0 => Seat::Person(uid),
            _ => match any_active() {
                Ok(true) => Seat::NoPerson,
                Ok(false) => Seat::Empty,
                Err(_) => Seat::Unknown,
            },
        }
    }

    /// Is ANY graphical session active, a greeter's or root's included? Only
    /// `Type` and `Active` count: the person walk also needs a `Name` and a
    /// parseable `User`, and a session it skips for want of one is still a
    /// screen someone may be at. `Err` when `loginctl` could not be asked at
    /// all, which is never "no session" (found in review: both folded into
    /// one `Err` before, and read as an empty seat).
    fn any_graphical_session() -> anyhow::Result<bool> {
        use anyhow::Context as _;
        let list = std::process::Command::new("loginctl")
            .args(["list-sessions", "--no-legend", "--no-pager"])
            .output()
            .context("spawning loginctl")?;
        anyhow::ensure!(
            list.status.success(),
            "loginctl list-sessions: {}",
            list.status
        );
        Ok(any_active_in(
            &String::from_utf8_lossy(&list.stdout),
            |id| {
                std::process::Command::new("loginctl")
                    .args([
                        "show-session",
                        id,
                        "--no-pager",
                        "-p",
                        "Type",
                        "-p",
                        "Active",
                    ])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            },
        ))
    }

    /// The pure half of [`any_graphical_session`]. `list` is `loginctl
    /// list-sessions --no-legend`, of which only the first column is read
    /// (its other columns move between systemd releases; `companion` reads
    /// it the same way); `show` is one session's `Type=`/`Active=` lines, or
    /// `None` for a session that went away between the two asks.
    pub(super) fn any_active_in(list: &str, show: impl Fn(&str) -> Option<String>) -> bool {
        list.lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter_map(show)
            .any(|props| {
                let field = |k: &str| {
                    props
                        .lines()
                        .find_map(|l| l.trim().strip_prefix(k)?.strip_prefix('='))
                        .map(str::trim)
                };
                matches!(field("Type"), Some("x11" | "wayland")) && field("Active") == Some("yes")
            })
    }

    /// Launch the recorder in the session signed in as `uid`: the variables
    /// that put a process in that session, then the one privilege drop
    /// (`exec::drop_to_std`: groups, then gid, then uid, verified).
    pub(super) fn spawn_session_user(
        uid: u32,
        exe: &Path,
        args: &[OsString],
        env: &[(String, String)],
    ) -> std::io::Result<Launched> {
        let session = session_of(uid)?;
        // The two a session is made of (the uid drop is what makes them
        // usable: the runtime dir is 0700, the bus checks `SO_PEERCRED`),
        // the display, and the X cookie without which an X11 capture gets
        // `Authorization required`.
        let mut session_env = vec![
            ("XDG_RUNTIME_DIR".to_string(), format!("/run/user/{uid}")),
            (
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                format!("unix:path=/run/user/{uid}/bus"),
            ),
        ];
        let wayland = session.wayland_display.is_some();
        if let Some(d) = x_display(session.display, wayland, || {
            x_display_owned_by(Path::new(X_SOCKETS), uid)
        }) {
            session_env.push(("DISPLAY".to_string(), d));
        }
        if let Some(w) = session.wayland_display {
            session_env.push(("WAYLAND_DISPLAY".to_string(), w));
        }
        if let Some(xa) = crate::apps::find_xauthority(uid) {
            session_env.push(("XAUTHORITY".to_string(), xa.to_string_lossy().into_owned()));
        }
        spawn_as_account(&session.name, &session_env, exe, args, env)
    }

    /// #3857 — the session signed in as `uid`, from the walk every caller on
    /// a blocking thread shares
    /// ([`crate::companion::graphical_session_within`]), 1.5 s at most: with
    /// logind hung, the launch is refused with the reason in that time, and
    /// asks while it hangs hold one walk. logind's own answer keeps its words.
    fn session_of(uid: u32) -> std::io::Result<crate::companion::GraphicalSession> {
        crate::companion::graphical_session_within(Some(uid), true).map_err(|e| {
            std::io::Error::other(format!("the session signed in as uid {uid}: {}", e.words()))
        })
    }

    /// Where X servers put their sockets.
    const X_SOCKETS: &str = "/tmp/.X11-unix";

    /// FR-85 P2e — the `DISPLAY` for a session: logind's word, else the X
    /// server the person is running.
    ///
    /// ⚠️ Measured on Ubuntu 24.04, GNOME on X11: GDM starts Xorg as the
    /// person, with `-displayfd`, and logind never hears the number, so
    /// `Display=` is empty for a session that has a display. A recorder
    /// launched from that word has no `DISPLAY` and never reads a frame.
    ///
    /// A Wayland session stays out of this: its `DISPLAY` would be Xwayland's,
    /// and capture refuses that empty root.
    fn x_display(
        logind: Option<String>,
        wayland: bool,
        find: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        logind.or_else(|| if wayland { None } else { find() })
    }

    /// The lowest display whose socket `uid` owns. A server started as the
    /// person leaves its socket in their name, and the one their login started
    /// comes first: a VNC server or an Xvfb of theirs takes a higher number.
    fn x_display_owned_by(dir: &Path, uid: u32) -> Option<String> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            // `DirEntry::metadata` does not follow a link: a link is no server.
            .filter(|e| {
                e.metadata()
                    .is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid)
            })
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix('X')?
                    .parse::<u32>()
                    .ok()
            })
            .min()
            .map(|n| format!(":{n}"))
    }

    /// The launch itself, apart from the session lookup, so a test can run
    /// it as an account that has no session (`nobody`).
    pub(super) fn spawn_as_account(
        account: &str,
        session_env: &[(String, String)],
        exe: &Path,
        args: &[OsString],
        env: &[(String, String)],
    ) -> std::io::Result<Launched> {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .envs(session_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        crate::exec::drop_to_std(&mut cmd, account).map_err(std::io::Error::other)?;
        super::launch_piped(tokio::process::Command::from(cmd))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        /// These need root. Skipped elsewhere, unless the privileged lane
        /// says root is required, and then an unprivileged run FAILS rather
        /// than passing by skipping.
        fn root() -> bool {
            // SAFETY: reads our own credentials.
            let root = unsafe { libc::geteuid() } == 0;
            if !root && std::env::var_os("ROOMLERD_TEST_REQUIRE_ROOT").is_some() {
                panic!("ROOMLERD_TEST_REQUIRE_ROOT is set and this test is not running as root");
            }
            root
        }

        fn nobody() -> Account {
            Account::by_name("nobody").expect("the `nobody` account")
        }

        /// #3857 — the recorder's launch takes the person's session from the
        /// walk every blocking caller shares: with logind held, it is refused
        /// within the walk's wait, with the reason and the uid, and nothing
        /// is launched.
        ///
        /// Red before #3857: the walk ran on the launch's thread for as long
        /// as logind held it.
        #[test]
        fn a_held_walk_refuses_the_recorders_session_within_its_wait() {
            use crate::companion::SESSION_WALK_WAIT;
            use crate::companion::session_walk_stand_in::{
                Held, OpenedAtTheEnd, StandIn, ana, blocking,
            };
            let held = Held::default();
            let _opened = OpenedAtTheEnd(held.clone());
            let stood = StandIn::held(&held, ana());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let asked = std::time::Instant::now();
                let found = blocking(&stood, || session_of(4242));
                let _ = tx.send((found, asked.elapsed()));
            });
            let (found, waited) = rx
                .recv_timeout(SESSION_WALK_WAIT + std::time::Duration::from_secs(1))
                .expect("the launch is refused within the walk's wait");
            let why = found
                .expect_err("logind held, and a session came back")
                .to_string();
            assert!(
                why.contains("uid 4242") && why.contains("no answer"),
                "the refusal names the uid and says logind gave no answer: {why}"
            );
            assert!(
                waited >= SESSION_WALK_WAIT,
                "refused in {waited:?}, before the walk's wait"
            );
        }

        /// The control: a walk in time gives the recorder the session signed
        /// in as the uid, asked for persons only, and logind's own "nobody"
        /// keeps its words.
        #[test]
        fn a_walk_in_time_gives_the_recorder_its_session_as_today() {
            use crate::companion::session_walk_stand_in::{StandIn, ana, blocking};
            let stood = StandIn::new(|want_uid, users_only| {
                assert!(users_only, "the recorder asks for persons only");
                match want_uid {
                    Some(4242) => Ok(ana()),
                    _ => Err(
                        "no active graphical session — nobody is at this machine's screen".into(),
                    ),
                }
            });
            assert_eq!(blocking(&stood, || session_of(4242)).ok(), Some(ana()));
            let why = blocking(&stood, || session_of(1000))
                .expect_err("nobody at the screen")
                .to_string();
            assert_eq!(
                why,
                "the session signed in as uid 1000: no active graphical session — nobody is at \
                 this machine's screen"
            );
        }

        /// #3855 — the recorder launches as the person through the one drop
        /// (`exec::drop_to_std`), and acts as them through their ids
        /// (`Account::by_uid`: `exec::account_name`, then
        /// `exec::account_ids`), each on a blocking thread. With the
        /// account database stalled, both are refused within the account
        /// lookup's wait with the try-again words, and nothing is launched.
        ///
        /// Red before #3855: each looked the account up on its blocking
        /// thread for as long as the account database did not answer.
        #[test]
        fn a_stalled_account_lookup_refuses_the_recorder_within_its_wait() {
            use crate::exec::account_stand_in as database;
            use std::sync::{Arc, Condvar, Mutex, PoisonError};
            type Gate = Arc<(Mutex<bool>, Condvar)>;
            /// Lets the stalled database go when dropped.
            struct LetGo(Gate);
            impl Drop for LetGo {
                fn drop(&mut self) {
                    *self.0.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
                    self.0.1.notify_all();
                }
            }
            let gate: Gate = Arc::default();
            let _let_go = LetGo(gate.clone());
            let stalled = database::StandIn::new(move |_| {
                let (gone, let_go) = &*gate;
                let gone = gone.lock().unwrap_or_else(PoisonError::into_inner);
                drop(
                    let_go
                        .wait_while(gone, |gone| !*gone)
                        .unwrap_or_else(PoisonError::into_inner),
                );
                Err("the stalled account database was let go".into())
            });
            type Probe = Box<dyn FnOnce() -> Result<(), String> + Send>;
            let probes: [(&str, Probe); 2] = [
                (
                    "the launch",
                    Box::new(|| {
                        spawn_as_account("i3855-person", &[], Path::new("/bin/true"), &[], &[])
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    }),
                ),
                (
                    "acting as them",
                    Box::new(|| {
                        super::super::as_identity(
                            super::super::Identity::SessionUser { uid: 4_000_000 },
                            || (),
                        )
                    }),
                ),
            ];
            let wait = crate::exec::ACCOUNT_LOOKUP_WAIT;
            for (what, probe) in probes {
                let (tx, rx) = std::sync::mpsc::channel();
                let stood = stalled.clone();
                let asked = std::time::Instant::now();
                std::thread::spawn(move || {
                    let took = database::blocking(&stood, probe);
                    let _ = tx.send((took, asked.elapsed()));
                });
                let (took, waited) = rx
                    .recv_timeout(wait + std::time::Duration::from_secs(1))
                    .unwrap_or_else(|_| {
                        panic!("{what}: no answer within the account lookup's wait")
                    });
                let refused = took.expect_err("nothing resolves while the database stalls");
                assert!(
                    waited >= wait,
                    "{what} was refused in {waited:?}, before its wait"
                );
                assert!(
                    refused.contains(crate::exec::ACCOUNT_LOOKUP_TRY_AGAIN),
                    "{what}: the refusal says to try again: {refused}"
                );
            }
        }

        /// FR-85 P2e — logind's word first, then the person's own server,
        /// and never Xwayland for a Wayland session.
        #[test]
        fn the_display_is_logind_s_word_then_the_person_s_own_server() {
            let found = || Some(":7".to_string());
            assert_eq!(
                x_display(Some(":1".into()), false, found).as_deref(),
                Some(":1")
            );
            assert_eq!(
                x_display(None, false, found).as_deref(),
                Some(":7"),
                "GNOME on X11 under GDM: logind's Display= is empty"
            );
            assert_eq!(x_display(None, true, found), None, "a Wayland session");
            assert_eq!(x_display(None, false, || None), None);
        }

        /// FR-85 P2e — only a socket this person owns, named for a display,
        /// is theirs, and the lowest of them is the one their login started.
        #[test]
        fn the_x_display_is_the_lowest_socket_the_person_owns() {
            use std::os::unix::net::UnixListener;
            let dir = tempfile::tempdir().unwrap();
            // SAFETY: reads our own credentials.
            let me = unsafe { libc::geteuid() };
            let _session = UnixListener::bind(dir.path().join("X5")).unwrap();
            let _vnc = UnixListener::bind(dir.path().join("X7")).unwrap();
            // None of these is a display of theirs, and the two that would
            // parse sort below the real one, so taking either shows.
            std::fs::write(dir.path().join("X0"), b"").unwrap();
            std::os::unix::fs::symlink(dir.path().join("X5"), dir.path().join("X1")).unwrap();
            let _named = UnixListener::bind(dir.path().join("Xother")).unwrap();
            assert_eq!(x_display_owned_by(dir.path(), me).as_deref(), Some(":5"));
            assert_eq!(
                x_display_owned_by(dir.path(), me.wrapping_add(1)),
                None,
                "someone else's server"
            );
            assert_eq!(x_display_owned_by(&dir.path().join("absent"), me), None);
        }

        /// Work done as the person gets only the person's rights: a folder
        /// only root may write is refused, a `root:root 0640` file only
        /// root's group may read is refused (red without the per-thread
        /// groups: root's group 0 reads it), and afterwards the thread is
        /// root again.
        #[test]
        fn work_done_as_the_person_gets_only_the_persons_rights() {
            if !root() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            // A file only group root may read, in a folder anyone may enter.
            let open = tempfile::tempdir().unwrap();
            std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            let grouped = open.path().join("grouped");
            std::fs::write(&grouped, b"group root's").unwrap();
            std::fs::set_permissions(&grouped, std::fs::Permissions::from_mode(0o640)).unwrap();

            // The control: root writes one and reads the other.
            std::fs::write(dir.path().join("as-root"), b"x").unwrap();
            std::fs::read(&grouped).unwrap();

            let person = nobody();
            let (write, read) = {
                let _as_them = FsIdentity::begin(&person).expect("taking on nobody");
                (
                    std::fs::write(dir.path().join("as-nobody"), b"x"),
                    std::fs::read(&grouped),
                )
            };
            let write = write.expect_err("nobody wrote into a folder only root may write");
            assert_eq!(
                write.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{write}"
            );
            let read = read.expect_err("nobody read a file only root's group may read");
            assert_eq!(read.kind(), std::io::ErrorKind::PermissionDenied, "{read}");

            // And the thread is root again: the same write goes through.
            assert_eq!(fsuid(), 0);
            std::fs::write(dir.path().join("root-again"), b"x")
                .expect("the thread is root again after the guard");
        }

        /// The recorder launched as the person IS the person: their uid, not
        /// root's, and none of root's groups (`id` reports what the child got).
        #[test]
        fn the_launch_runs_as_the_person_with_the_persons_groups() {
            if !root() {
                return;
            }
            let person = nobody();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let out = rt.block_on(async {
                use tokio::io::AsyncReadExt;
                let mut l = spawn_as_account(&person.name, &[], Path::new("/usr/bin/id"), &[], &[])
                    .expect("launch as nobody");
                drop(l.stdin.take());
                let mut out = String::new();
                l.stdout.read_to_string(&mut out).await.unwrap();
                l.child.wait().await;
                out
            });
            let uid = format!("uid={}(", person.uid);
            assert!(out.contains(&uid), "not nobody: {out}");
            assert!(
                !out.contains("(root)"),
                "a root group survived the drop: {out}"
            );
        }

        #[test]
        fn root_is_never_the_account_a_session_resolves_to() {
            assert!(Account::by_uid(0).is_err());
        }

        /// FR-85 decision 6: a greeter, and root's own desktop, are a login
        /// screen — someone may be at them — distinct from no active
        /// graphical session, and a logind that cannot be asked is neither.
        /// Red when the second walk is skipped (a greeter reads as nobody),
        /// or when its failure reads as "no session".
        #[test]
        fn a_greeter_is_a_login_screen_not_an_empty_seat() {
            // A person: no second walk.
            assert_eq!(
                classify(Some(1000), || panic!(
                    "asked for any session with a person found"
                )),
                Seat::Person(1000)
            );
            // A greeter at the login screen: no `Class=user` session, one active.
            assert_eq!(classify(None, || Ok(true)), Seat::NoPerson);
            // root's own desktop: never recorded as, and someone is at it.
            assert_eq!(classify(Some(0), || Ok(true)), Seat::NoPerson);
            // logind answers: no active graphical session.
            assert_eq!(classify(None, || Ok(false)), Seat::Empty);
            // logind could not be asked: not "no session".
            assert_eq!(
                classify(None, || Err(anyhow::anyhow!("spawning loginctl"))),
                Seat::Unknown
            );
        }

        /// The second walk counts any ACTIVE graphical session, whoever's,
        /// from `loginctl`'s own output (its layout per systemd 255/257):
        /// only `Type` and `Active` decide. Red when a greeter's session is
        /// filtered out, or a text console or an inactive session counts.
        #[test]
        fn any_active_graphical_session_counts_whoevers_it_is() {
            let list = "c1  128 gdm     seat0 tty1 active no -\n\
                        3  1000 alice   seat0 tty2 online no -\n\
                        7     0 root          pts/0 active no -\n";
            let props = |c1: &'static str, s3: &'static str, s7: &'static str| {
                move |id: &str| match id {
                    "c1" => Some(c1.to_string()),
                    "3" => Some(s3.to_string()),
                    "7" => Some(s7.to_string()),
                    _ => None,
                }
            };
            // The greeter is the active graphical session.
            assert!(any_active_in(
                list,
                props(
                    "Type=x11\nActive=yes\n",
                    "Type=wayland\nActive=no\n",
                    "Type=tty\nActive=yes\n"
                )
            ));
            // A Wayland greeter too.
            assert!(any_active_in(
                list,
                props(
                    "Type=wayland\nActive=yes\n",
                    "Type=wayland\nActive=no\n",
                    "Type=tty\nActive=yes\n"
                )
            ));
            // Only an inactive desktop and an active text console: none.
            assert!(!any_active_in(
                list,
                props(
                    "Type=x11\nActive=no\n",
                    "Type=wayland\nActive=no\n",
                    "Type=tty\nActive=yes\n"
                )
            ));
            // Sessions gone between the two asks, and an empty list: none.
            assert!(!any_active_in(list, |_| None));
            assert!(!any_active_in("", |_| panic!("no session to ask about")));
        }

        /// FR-85 decision 6 — the refusal's whole table. A greeter refuses
        /// whatever the recorder could reach; an empty or unknown seat
        /// refuses when a real screen is reachable anyway (review: "no
        /// logind session" is not "no screen" under DRM, or with a DISPLAY
        /// inherited from someone's session); the host's own virtual
        /// desktop and the synthetic source never refuse. Red, each on its
        /// own: the reach ignored (DISPLAY and DRM record unattended), the
        /// virtual desktop not recognised (every greeter host refused), an
        /// unknown seat read as empty-with-nothing-reachable.
        #[test]
        fn a_screen_someone_may_be_at_refuses_and_no_ones_does_not() {
            let none = Reach::default();
            let display = Reach {
                display: true,
                ..none
            };
            let drm = Reach { drm: true, ..none };
            let own = Reach {
                own_virtual_desktop: true,
                display: true,
                ..none
            };
            let synthetic = Reach {
                synthetic: true,
                ..none
            };
            // Someone signed in: recorded as them, never refused here.
            for r in [none, display, drm, own, synthetic] {
                assert!(!shows_a_screen(Seat::Person(1000), r), "{r:?}");
            }
            // A greeter or root's desktop: refused, unless no one's screen.
            for r in [none, display, drm] {
                assert!(shows_a_screen(Seat::NoPerson, r), "{r:?}");
            }
            // No session, or none knowable: refused when a screen is reachable.
            for seat in [Seat::Empty, Seat::Unknown] {
                assert!(!shows_a_screen(seat, none), "{seat:?}: nothing to capture");
                assert!(shows_a_screen(seat, display), "{seat:?} with a DISPLAY");
                assert!(shows_a_screen(seat, drm), "{seat:?} with DRM");
            }
            // The host's own virtual desktop and the synthetic source.
            for seat in [Seat::NoPerson, Seat::Empty, Seat::Unknown] {
                assert!(!shows_a_screen(seat, own), "{seat:?}");
                assert!(!shows_a_screen(seat, synthetic), "{seat:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(windows: bool, service: bool, high: bool, console: Option<u32>) -> Facts {
        Facts {
            windows,
            linux: false,
            service_account: service,
            above_medium: high,
            console_session: console,
            console_uid: None,
            not_known_yet: false,
            login_screen: false,
        }
    }

    /// Linux: `console` is the uid at the active graphical session.
    fn linux(root: bool, console: Option<u32>) -> Facts {
        Facts {
            windows: false,
            linux: true,
            service_account: root,
            above_medium: false,
            console_session: None,
            console_uid: console,
            not_known_yet: false,
            login_screen: false,
        }
    }

    /// The same facts, at a login screen.
    fn at_login(f: Facts) -> Facts {
        Facts {
            login_screen: true,
            ..f
        }
    }

    /// The same facts, with who is at the screen not told in time (#3830).
    fn not_known(f: Facts) -> Facts {
        Facts {
            not_known_yet: true,
            ..f
        }
    }

    /// #3830 — a root daemon that could not tell in time who is at the
    /// screen refuses by that name, ahead of the login screen and of
    /// "nobody", so a remote recording never runs unattended on a timeout.
    /// An identity that is not the service's never asks. Red when the flag is
    /// ignored: the facts read as "nobody", and a remote start records
    /// unattended with no banner while someone may be signed in.
    #[test]
    fn who_is_at_the_screen_not_told_in_time_refuses_by_that_name() {
        assert_eq!(
            decide_from(not_known(linux(true, None))),
            Err(Refusal::NotKnownYet)
        );
        assert_eq!(
            decide_from(not_known(at_login(linux(true, None)))),
            Err(Refusal::NotKnownYet),
            "ahead of the login screen"
        );
        assert_eq!(
            decide_from(not_known(linux(false, None))),
            Ok(Identity::Inherit),
            "a user unit records as itself"
        );
        // #3471 — the same for a Windows service, at its sign-in screen or not.
        for service in [
            f(true, true, true, None),
            at_login(f(true, true, true, None)),
        ] {
            assert_eq!(decide_from(not_known(service)), Err(Refusal::NotKnownYet));
        }
        assert_eq!(
            decide_from(not_known(f(true, false, true, None))),
            Ok(Identity::RestrictedCopy),
            "a worker that is no service records as its own person"
        );
        assert_eq!(
            Refusal::NotKnownYet.message(),
            tunnel_core::localapi::CANNOT_TELL_WHO_IS_AT_THE_SCREEN,
            "the files' and the person socket's words for the same cause"
        );
    }

    #[test]
    fn the_identity_rule_as_a_table() {
        // An ordinary user: nothing to change.
        assert_eq!(
            decide_from(f(true, false, false, None)),
            Ok(Identity::Inherit)
        );
        assert_eq!(
            decide_from(f(false, false, false, None)),
            Ok(Identity::Inherit)
        );
        // An elevated worker: never records elevated.
        assert_eq!(
            decide_from(f(true, false, true, None)),
            Ok(Identity::RestrictedCopy)
        );
        // SYSTEM with someone at the console: as them.
        assert_eq!(
            decide_from(f(true, true, true, Some(3))),
            Ok(Identity::ConsoleUser { session: 3 })
        );
        // SYSTEM with nobody: refused, never "as SYSTEM".
        assert_eq!(
            decide_from(f(true, true, true, None)),
            Err(Refusal::NoConsoleUser)
        );
        // root on macOS: refused until the drop exists there.
        assert_eq!(
            decide_from(f(false, true, false, None)),
            Err(Refusal::RootDaemon)
        );
        // root on Linux with someone at the screen: as them.
        assert_eq!(
            decide_from(linux(true, Some(1000))),
            Ok(Identity::SessionUser { uid: 1000 })
        );
        // root on Linux with nobody: refused, never "as root".
        assert_eq!(decide_from(linux(true, None)), Err(Refusal::NoConsoleUser));
        // An ordinary Linux user (a user unit): nothing to change, whoever
        // else is signed in.
        assert_eq!(decide_from(linux(false, Some(1000))), Ok(Identity::Inherit));
    }

    /// FR-85 decision 6: a login screen is not an empty seat. Nobody is
    /// signed in to record as, but someone may be standing at it, so the
    /// refusal is its own — the one the unattended exception never covers.
    /// Red when `login_screen` is ignored: both read `NoConsoleUser`, and a
    /// remote recording starts at a greeter with no banner anywhere.
    #[test]
    fn a_login_screen_is_not_nobody() {
        // SYSTEM, a console session with nobody signed in at it.
        assert_eq!(
            decide_from(at_login(f(true, true, true, None))),
            Err(Refusal::LoginScreen)
        );
        // root, a greeter (or root's own desktop) at the active session.
        assert_eq!(
            decide_from(at_login(linux(true, None))),
            Err(Refusal::LoginScreen)
        );
        // Someone signed in wins, whatever else is on the console.
        assert_eq!(
            decide_from(at_login(f(true, true, true, Some(3)))),
            Ok(Identity::ConsoleUser { session: 3 })
        );
        assert_eq!(
            decide_from(at_login(linux(true, Some(1000)))),
            Ok(Identity::SessionUser { uid: 1000 })
        );
        // An identity that is not the service's never asks.
        assert_eq!(
            decide_from(at_login(f(true, false, false, None))),
            Ok(Identity::Inherit)
        );
        assert_eq!(
            decide_from(at_login(linux(false, None))),
            Ok(Identity::Inherit)
        );
        // The message says what is on the screen, not who the service is.
        let m = Refusal::LoginScreen.message();
        assert!(
            m.contains("sign-in screen") || m.contains("login screen"),
            "{m}"
        );
        assert_ne!(Refusal::LoginScreen, Refusal::NoConsoleUser);
    }

    /// The refusal a Linux root daemon gives names root, not SYSTEM.
    #[test]
    fn a_refusal_names_the_account_this_service_runs_as() {
        let m = Refusal::NoConsoleUser.message();
        assert!(m.contains("this device service runs as"), "{m}");
        if cfg!(windows) {
            assert!(m.contains("SYSTEM"), "{m}");
        } else {
            assert!(m.contains("root") && !m.contains("SYSTEM"), "{m}");
        }
    }

    #[test]
    fn the_kill_switch_reads_only_an_explicit_off() {
        for off in ["0", "false", "OFF", " no ", "False"] {
            assert!(switched_off(Some(off)), "{off:?}");
        }
        // Unset, empty, on, or a typo: recording stays as its gates say.
        for on in [
            None,
            Some(""),
            Some("1"),
            Some("true"),
            Some("of"),
            Some("disable"),
        ] {
            assert!(!switched_off(on), "{on:?}");
        }
    }

    /// A test run is an ordinary account or an elevated one, never SYSTEM
    /// or (outside a container) root; the probe must read it as such.
    #[test]
    fn this_process_is_not_refused() {
        #[cfg(unix)]
        // SAFETY: reads our own credentials.
        if unsafe { libc::geteuid() } == 0 {
            return; // a root container: the refusal is right
        }
        assert!(HERE.decide_now().is_ok(), "{:?}", HERE.facts_now());
    }

    /// #3471 — a service's facts before the console lookup's word is filled in
    /// decide nothing: "not known yet", never "nobody", which a remote start
    /// reads as leave to record unattended. So a caller that forgets the lookup
    /// is refused. Red when they say nothing of the seat.
    #[test]
    fn a_service_nobody_asked_about_decides_nothing() {
        for (windows, linux) in [(true, false), (false, true)] {
            let bare = Facts {
                windows,
                linux,
                ..Facts::unseen(true, true)
            };
            assert_eq!(decide_from(bare), Err(Refusal::NotKnownYet), "{bare:?}");
        }
        // A process that is no service is who it is, with nobody to ask.
        let own = Facts::unseen(false, false);
        assert_eq!(decide_from(own), Ok(Identity::Inherit), "{own:?}");
    }

    /// #3471 — the daemon's own decisions, through the one body it has with the
    /// stand-in: a process that is no service asks nobody, whichever way it is
    /// asked, and priming a service's lookup starts one and waits for nothing.
    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn only_a_service_asks_who_is_at_the_screen() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        static ASKED_BY_ORDINARY: AtomicUsize = AtomicUsize::new(0);
        const HANGS: Duration = Duration::from_secs(2);
        let service = Decider::service_over(
            || {
                ASKED.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(HANGS);
                console::Seat::NoPerson
            },
            Duration::from_millis(50),
        );
        let ordinary = Decider {
            facts: || Facts::unseen(false, false),
            #[cfg(target_os = "linux")]
            reach: unix::Reach::default,
            console: console::Console::over(
                || {
                    ASKED_BY_ORDINARY.fetch_add(1, Ordering::SeqCst);
                    console::Seat::NoPerson
                },
                Duration::from_millis(50),
            ),
        };
        ordinary.prime();
        assert_eq!(ordinary.decide_now(), Ok(Identity::Inherit));
        assert_eq!(ordinary.decide().await, Ok(Identity::Inherit));
        assert_eq!(ordinary.decide_fresh().await, Ok(Identity::Inherit));

        let began = Instant::now();
        service.prime();
        assert!(began.elapsed() < HANGS / 2, "{:?}", began.elapsed());
        while ASKED.load(Ordering::SeqCst) == 0 {
            assert!(began.elapsed() < HANGS * 5, "priming asks");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(service.decide_now(), Err(Refusal::NotKnownYet));
        assert_eq!(service.decide().await, Err(Refusal::NotKnownYet));
        assert_eq!(service.decide_fresh().await, Err(Refusal::NotKnownYet));
        assert_eq!(ASKED.load(Ordering::SeqCst), 1, "one asked, and only it");
        // Read last: a lookup of its own would have begun by now.
        assert_eq!(ASKED_BY_ORDINARY.load(Ordering::SeqCst), 0, "asks nobody");
    }

    /// The recorder's file is open in another program that does not let go of
    /// it: the launch ends and says so, whoever it is launched as.
    #[cfg(windows)]
    #[test]
    fn a_launch_does_not_wait_for_another_program_that_has_the_file() {
        use roomler_node_core::machine_tree::test_support::elevated_or_skip;
        use roomler_node_core::no_wait::test_support::{Holder, Kind, within};
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("recorder.exe");
        let system = std::env::var("SystemRoot").expect("the Windows folder");
        std::fs::copy(format!(r"{system}\System32\cmd.exe"), &exe).expect("copy");
        let launch = |identity: Identity| {
            let exe = exe.clone();
            within(std::time::Duration::from_secs(60), move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime");
                let _in_it = runtime.enter();
                let args = ["/d", "/c", "exit 0"].map(OsString::from);
                spawn(identity, &exe, &args, &[]).map(drop)
            })
            .expect("it waits for the other program")
        };
        let mut identities = vec![Identity::Inherit];
        if elevated_or_skip("the launch of a restricted copy") {
            identities.push(Identity::RestrictedCopy);
        }
        for identity in identities {
            let holder = Holder::of(&exe, Kind::Batch);
            let e = launch(identity).expect_err("held");
            assert!(roomler_node_core::no_wait::is_held(&e), "{identity:?}: {e}");
            drop(holder);
            launch(identity).expect("control");
        }
    }
}
