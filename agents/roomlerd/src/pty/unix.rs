// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The Unix half of [`crate::pty`] — a pty pair, a login shell, and two pumps.
//!
//! # A session's descriptors stay with the session
//!
//! Both ends of the pty are close-on-exec, so no program the daemon starts
//! holds them, and the shell keeps its terminal on 0-2 and nothing else.
//!
//! - **Linux** asks for the flag in the calls that create the ends:
//!   `posix_openpt(O_CLOEXEC)`, then the slave through `TIOCGPTPEER`, or by
//!   its `ptsname_r` path where the kernel predates 4.13 (glibc's own
//!   `openpty` order). No other thread can fork in between.
//! - **macOS** has no `ptsname_r`, and its `ptsname` answers in a static
//!   buffer that two sessions opening at once would share. So it keeps
//!   `openpty`, one call declared for both platforms, and marks both ends on
//!   the next line. A child forked on another thread in between gets copies
//!   of them, unless it sweeps.
//! - The shell sweeps ([`tunnel_core::child::inherit_only_stdio_async`]), as
//!   every child that runs a caller's code does, so it holds nothing above
//!   stderr whatever the parent's other threads were doing.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tracing::{debug, warn};

use super::WinSize;
use crate::session_stop::{self, Open};

/// How long a session's processes have to end by themselves once they are hung
/// up ([`PtyProcess::end`]): time for a shell to write its history.
const HANGUP_GRACE: Duration = Duration::from_millis(500);

/// A pseudo-terminal with a process attached to its slave side.
///
/// Dropping this hangs the process group up — see [`PtyProcess::kill_group`] for
/// why that is the group and not just the child.
#[derive(Debug)]
pub struct PtyProcess {
    /// The master side, non-blocking, shared by the read and write pumps.
    /// `AsyncFd` permits concurrent readable/writable interest on one fd,
    /// which is exactly the two-pump shape an interactive session needs.
    master: Arc<AsyncFd<OwnedFd>>,
    child: tokio::process::Child,
    /// #5457 — the session among those a stop of the daemon ends, until the shell is
    /// about to be collected.
    open: Option<Open>,
}

/// Open a pty pair. Returns `(master, slave)` as owned fds, both
/// close-on-exec in the calls that create them.
#[cfg(target_os = "linux")]
fn open_pty(size: WinSize) -> io::Result<(OwnedFd, OwnedFd)> {
    let size = size.sane();
    let ws = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: opens a new pty master; the result is checked before use.
    let fd = unsafe { libc::posix_openpt(flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by posix_openpt and is owned by nothing else.
    let master = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: both take the live master and touch nothing else.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0
        || unsafe { libc::unlockpt(master.as_raw_fd()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // The slave through the master itself (Linux 4.13 and later), with the
    // same flags; by its path where the kernel has no `TIOCGPTPEER`, which is
    // glibc's own `openpty` order.
    // SAFETY: an ioctl on the live master; the result is checked before use.
    let fd = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTPEER, flags) };
    let slave = if fd >= 0 {
        // SAFETY: `fd` was just returned by the ioctl and is owned by nothing else.
        unsafe { OwnedFd::from_raw_fd(fd) }
    } else {
        open_slave_by_path(&master)?
    };
    // The geometry, as `openpty` sets it, and like it, best-effort.
    // SAFETY: `ws` is a valid winsize the kernel only reads.
    unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    Ok((master, slave))
}

/// Open a pty pair. Returns `(master, slave)` as owned fds, both marked
/// close-on-exec on the line after `openpty`.
#[cfg(not(target_os = "linux"))]
fn open_pty(size: WinSize) -> io::Result<(OwnedFd, OwnedFd)> {
    let size = size.sane();
    // ⚠️ `mut`, and `*mut` pointers below, because the two platforms declare
    // this differently: Linux takes `termp`/`winp` as `*const`, macOS as
    // `*mut`. A `*mut` weakens to `*const` implicitly, so passing `*mut`
    // satisfies BOTH; passing `*const` compiles on Linux and fails on macOS —
    // which CI would never catch, since macOS only builds at release-tag time.
    // (It didn't: this shape broke the rc.422 release and nothing before it.)
    let mut ws = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    // SAFETY: both out-params are valid for writes; the name pointer is null
    // (we never need the slave's path) and the termios pointer is null
    // (kernel defaults are what a login shell expects).
    //
    // ⚠️ The `allow` is load-bearing, not laziness. On LINUX these really are
    // `*const`, so clippy is right that `&mut` is unnecessary — and taking its
    // advice reintroduces the exact bug that broke the rc.422 and rc.423
    // releases, because on macOS they are `*mut`. Passing `*mut` satisfies both
    // (it weakens implicitly); passing `*const` compiles here and fails there,
    // where CI never looks.
    #[allow(clippy::unnecessary_mut_passed)]
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty succeeded, so both are fresh fds this process owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    tunnel_core::child::set_cloexec(master.as_raw_fd())?;
    tunnel_core::child::set_cloexec(slave.as_raw_fd())?;
    Ok((master, slave))
}

/// Linux: open `master`'s slave by its path, close-on-exec.
#[cfg(target_os = "linux")]
fn open_slave_by_path(master: &OwnedFd) -> io::Result<OwnedFd> {
    let mut path: [libc::c_char; 64] = [0; 64];
    // SAFETY: `path` is valid for `path.len()` bytes; `ptsname_r` writes a
    // NUL-terminated name into it or answers an error number.
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), path.as_mut_ptr(), path.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    // SAFETY: `path` holds a NUL-terminated name.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by open and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Which shell to run when the client asked for a login shell.
///
/// `$SHELL` is deliberately NOT consulted: it describes the DAEMON's
/// environment (root's, or SYSTEM's), not the session's, and honouring it would
/// mean a session's shell depends on how the service happened to be started.
fn default_shell() -> String {
    for candidate in ["/bin/bash", "/bin/sh"] {
        if std::path::Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

impl PtyProcess {
    /// Spawn a login shell (or `shell -c <command>`) attached to a new pty.
    ///
    /// `run_as` goes through the same [`crate::exec::apply_run_as`] rules as
    /// every other execution path (by [`crate::exec::apply_run_as_at_home`],
    /// which also starts a person's shell in their home, FR-97 P5b), so the
    /// identity rules — and every refusal, such as `console_user` with nobody
    /// at the screen — are identical here. There is deliberately no separate
    /// privilege story for interactive sessions.
    ///
    /// #3822 — `async`: `console_user` asks who is at the screen from the
    /// caller's task (`exec::apply_run_as_at_home`). Windows' spawn takes the
    /// person's token itself and stays a plain call.
    pub async fn spawn(
        command: Option<&str>,
        term: &str,
        size: WinSize,
        run_as: &crate::exec::RunAs,
    ) -> Result<Self, String> {
        let (master, slave) = open_pty(size).map_err(|e| format!("could not open a pty: {e}"))?;

        let shell = default_shell();
        let mut cmd = tokio::process::Command::new(&shell);
        match command {
            // `-c` matches what sshd does for `ssh -t <node> <cmd>`.
            Some(c) => {
                cmd.arg("-c").arg(c);
            }
            // A leading `-` in argv[0] is how a shell is told it is a LOGIN
            // shell, which is what makes it read the profile files an operator
            // expects to have run.
            None => {
                let base = std::path::Path::new(&shell)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "sh".into());
                cmd.arg0(format!("-{base}"));
            }
        }

        // The three standard fds all point at the slave; that is what makes it
        // a terminal rather than three pipes. `Stdio::from` dup2s them into
        // place, so the pre_exec closure below does not have to.
        let dup = |what: &str| -> Result<std::process::Stdio, String> {
            slave
                .try_clone()
                .map(std::process::Stdio::from)
                .map_err(|e| format!("could not duplicate the pty slave for {what}: {e}"))
        };
        cmd.stdin(dup("stdin")?)
            .stdout(dup("stdout")?)
            .stderr(dup("stderr")?);

        // TERM is the one environment variable an interactive session cannot
        // do without — without it, anything curses-based refuses to draw.
        cmd.env(
            "TERM",
            if term.is_empty() {
                "xterm-256color"
            } else {
                term
            },
        );

        // Registered BEFORE `apply_run_as`'s own pre_exec so the terminal is
        // claimed while still privileged. Not strictly required (TIOCSCTTY
        // needs session leadership, not root) but it is the conventional order
        // and it keeps the drop as the last thing that happens before exec.
        //
        // SAFETY: both calls are async-signal-safe syscalls with no allocation
        // and no locks, which is the whole contract for `pre_exec`.
        unsafe {
            cmd.pre_exec(|| {
                // A controlling terminal can only be claimed by a session
                // leader, and the child inherits the daemon's session
                // otherwise — in which case Ctrl-C would signal the DAEMON's
                // process group rather than the session's.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // fd 0 is the slave (dup2'd above). `as _` because the request
                // argument is c_ulong on Linux and c_ulong-but-differently on
                // macOS — the same platform-width care the privilege drop
                // needed, and the same reason: macOS compiles at tag time only.
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        // FR-97 P5b — a person's shell starts in their home, as sshd's does.
        crate::exec::apply_run_as_at_home(&mut cmd, run_as).await?;

        // The shell keeps its terminal on 0-2 and nothing else: in the child,
        // after every step above, each descriptor above stderr is marked
        // close-on-exec. It marks and never closes, so it cannot undo the
        // drop, and std's exec-error pipe still works.
        tunnel_core::child::inherit_only_stdio_async(&mut cmd);

        let child = cmd
            .spawn()
            .map_err(|e| format!("could not start {shell}: {e}"))?;

        // The PARENT must drop the slave. While any process holds it open,
        // reads on the master never report end-of-file — so a session whose
        // shell had exited would hang forever instead of closing. This is the
        // single easiest thing to get wrong in a pty implementation.
        drop(slave);

        // Non-blocking is what makes `AsyncFd` legal: readiness tells us a read
        // will not block, and a blocking fd would stall a runtime worker if
        // that turned out to be wrong (spurious wakeups are permitted).
        set_nonblocking(master.as_raw_fd())
            .map_err(|e| format!("could not make the pty master non-blocking: {e}"))?;
        let master = Arc::new(
            AsyncFd::new(master).map_err(|e| format!("could not register the pty master: {e}"))?,
        );

        debug!(%shell, pgid = child.id(), cols = size.cols, rows = size.rows, "ssh: pty session started");
        let leader = child.id().and_then(|pid| pid.try_into().ok());
        let open = leader.and_then(session_stop::open_session);
        Ok(Self {
            master,
            child,
            open,
        })
    }

    /// A handle for writing client keystrokes into the terminal and resizing
    /// it, usable from a different task than the output pump.
    pub fn handle(&self) -> PtyHandle {
        PtyHandle {
            master: self.master.clone(),
        }
    }

    /// Read one chunk of terminal output. `Ok(0)` means the session ended.
    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.master.readable().await?;
            match guard.try_io(|inner| raw_read(inner.as_raw_fd(), buf)) {
                Ok(Ok(n)) => return Ok(n),
                // ⚠️ Linux reports EIO — not EOF — on a master whose slave has
                // been closed by the last process holding it. Treating that as
                // an error would surface a normal shell exit as a transport
                // failure on every single session.
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }

    /// Wait for the attached process and return its exit status in the form
    /// SSH carries (unsigned). A signal death maps to the shell convention
    /// 128+n rather than to 0, which is what `exit_status` would otherwise
    /// report for a killed process.
    ///
    /// #5457 — the shell is collected only once its session is out of what a stop of the
    /// daemon ends, which signals by its pid. While one runs, that is after it.
    pub async fn wait(&mut self) -> u32 {
        if let (Some(open), Some(leader)) = (&self.open, self.leader()) {
            if session_stop::exited(leader).await.is_ok() {
                open.leave().await;
            }
            self.open = None;
        }
        match self.child.wait().await {
            Ok(status) => {
                if let Some(code) = status.code() {
                    code.clamp(0, 255) as u32
                } else {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal().map(|s| 128 + s as u32).unwrap_or(1)
                }
            }
            Err(e) => {
                warn!(%e, "ssh: could not reap the pty session's process");
                1
            }
        }
    }

    /// End the session: hang it up, and kill what is left of it
    /// [`HANGUP_GRACE`] later.
    ///
    /// With `all`, as the session's access ends, that is every process of the
    /// shell's session (its session id): an interactive shell gives each of its
    /// jobs a group of its own. Without it, as the client has left, it is the
    /// shell's own group. The shell hangs its jobs up itself, and a job a person
    /// started to go on without them (`nohup`) does.
    ///
    /// Neither can reach a process that is not the session's:
    /// - The shell called `setsid`, so its pid is the id of its group and of its
    ///   session. The daemon, a command of the same person and another terminal
    ///   each have another.
    /// - That id is nobody else's until the shell is reaped, which [`wait`] alone
    ///   does, and nothing is signalled after that ([`leader`]).
    /// - What made a session of its own (`setsid`, a daemon's double fork) has
    ///   left this one, and a service started through the system's service
    ///   manager never was in it.
    ///
    /// #5457 — a stop of the daemon ends the session itself, with a longer grace, and the
    /// client that leaves in the middle of it takes none of that away.
    ///
    /// [`wait`]: Self::wait
    /// [`leader`]: Self::leader
    pub async fn end(&mut self, all: bool) {
        if session_stop::settled().await {
            return;
        }
        self.signal(all, libc::SIGHUP);
        tokio::time::sleep(HANGUP_GRACE).await;
        self.signal(all, libc::SIGKILL);
    }

    /// Hang up the whole process group, not just the shell.
    ///
    /// The shell is a session leader with children of its own; killing only it
    /// would orphan whatever it was running — a `tail -f` or an editor that
    /// keeps the pty alive and the session's resources with it. SIGHUP is the
    /// signal a terminal hangup actually delivers, so a shell handles it the
    /// way it was designed to.
    ///
    /// After [`wait`](Self::wait) it does nothing: the kernel hung the
    /// terminal's foreground group up as the shell exited.
    pub fn kill_group(&self) {
        self.signal(false, libc::SIGHUP);
    }

    /// Send `signal` to the shell's group, or to `all` of its session.
    fn signal(&self, all: bool, signal: libc::c_int) {
        let Some(leader) = self.leader() else {
            return;
        };
        if all && signal_session(leader, signal) {
            return;
        }
        // SAFETY: `killpg(2)` on the group our own child leads, and that child
        // is not reaped, so the id is still that group's.
        unsafe {
            libc::killpg(leader, signal);
        }
    }

    /// The shell's pid, the id of its group and of its session, for as long as
    /// it can be nobody else's: until the shell is reaped.
    fn leader(&self) -> Option<libc::pid_t> {
        let pid = self.child.id()? as libc::pid_t;
        (pid > 1).then_some(pid)
    }
}

/// Send `signal` to every process of session `sid`, once each. The leader is a
/// child of ours that is not reaped, so the id is still that session's.
///
/// A kill looks until it finds no other, because a program may start one while
/// the last look runs, and a killed one starts nothing more. A hangup looks once:
/// the kill comes after it. `false` when it found none at all, not even the
/// leader: the list could not be read.
pub(crate) fn signal_session(sid: libc::pid_t, signal: libc::c_int) -> bool {
    let looks = if signal == libc::SIGKILL { 64 } else { 1 };
    let mut told = std::collections::HashSet::new();
    for look in 1..=looks {
        let mut found = session_members(sid);
        found.retain(|pid| told.insert(*pid));
        if found.is_empty() {
            break;
        }
        if look == 64 {
            warn!(sid, "ssh: an ended session's processes still start others");
        }
        for pid in found {
            signal_member(pid, sid, signal);
        }
    }
    !told.is_empty()
}

/// Whether `pid` is a process of session `sid` now.
fn in_session(pid: libc::pid_t, sid: libc::pid_t) -> bool {
    // SAFETY: `getsid(2)` only reads.
    pid > 1 && unsafe { libc::getsid(pid) } == sid
}

/// The processes of session `sid`.
fn session_members(sid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut pids = session_stop::pids();
    pids.retain(|pid| in_session(*pid, sid));
    pids
}

/// Send `signal` to `pid`, a process of session `sid`.
///
/// The number may be another process's by the time it is signalled, if this one
/// has ended and been reaped by its parent since. On Linux 5.3 and later a
/// descriptor names the process for good, and the session is read again with it
/// in hand, so the signal reaches that process or none. Elsewhere the look comes
/// right before the signal: another process would need that very number within
/// those microseconds, and a kernel hands its numbers out in turn.
fn signal_member(pid: libc::pid_t, sid: libc::pid_t, signal: libc::c_int) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `pidfd_open(2)` touches no memory of ours.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if let Ok(fd) = RawFd::try_from(fd)
            && fd >= 0
        {
            // SAFETY: `fd` was just returned and is owned by nothing else.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if in_session(pid, sid) {
                let info = std::ptr::null::<libc::siginfo_t>();
                // SAFETY: a live descriptor, and no `siginfo_t` to read.
                unsafe {
                    libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, info, 0);
                }
            }
            return;
        }
    }
    if in_session(pid, sid) {
        // SAFETY: a plain `kill(2)` on the process just looked at.
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        // A dropped session must not leave a shell running against a master
        // nobody reads — that is a process leak reachable from the network.
        // What ends a session on purpose is `end`, and a stop of the daemon has
        // ended it before it drops the task that would (`session_stop`).
        self.kill_group();
        // Ahead of `child`, whose drop leaves the shell to be collected.
        self.open = None;
    }
}

/// Write and resize half of a [`PtyProcess`], separable so the input pump and
/// the output pump can run as independent tasks.
#[derive(Clone)]
pub struct PtyHandle {
    master: Arc<AsyncFd<OwnedFd>>,
}

impl PtyHandle {
    /// Write client input into the terminal, looping until all of it lands —
    /// a short write on a pty is normal when the line discipline's buffer is
    /// full, and dropping the remainder would silently eat keystrokes.
    pub async fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let mut guard = self.master.writable().await?;
            match guard.try_io(|inner| raw_write(inner.as_raw_fd(), buf)) {
                Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(Ok(n)) => buf = &buf[n..],
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    /// Tell the terminal its new geometry.
    ///
    /// This is what makes a resized client window reflow rather than keep
    /// drawing at the old size; the kernel also sends SIGWINCH to the
    /// foreground group, which is how applications learn to redraw.
    pub fn resize(&self, size: WinSize) -> io::Result<()> {
        let size = size.sane();
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: a well-formed winsize for an fd this struct owns.
        let rc = unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                std::ptr::addr_of!(ws),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl on an fd we own.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn raw_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for `buf.len()` writes.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn raw_write(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for `buf.len()` reads.
    let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_pty_hands_back_two_usable_fds() {
        let (master, slave) = open_pty(WinSize { cols: 80, rows: 24 }).expect("a pty pair");
        assert!(master.as_raw_fd() >= 0);
        assert!(slave.as_raw_fd() >= 0);
        assert_ne!(master.as_raw_fd(), slave.as_raw_fd());
    }

    /// A shell that was reaped is signalled no more: its pid may be another
    /// process's by then.
    #[tokio::test]
    async fn a_reaped_shell_is_not_signalled() {
        let size = WinSize { cols: 80, rows: 24 };
        let mut pty = PtyProcess::spawn(Some("exit 3"), "xterm", size, &crate::exec::RunAs::Daemon)
            .await
            .expect("a shell");
        assert!(pty.leader().is_some());
        assert_eq!(pty.wait().await, 3);
        assert_eq!(pty.leader(), None);
    }

    /// What the end of a terminal's session reaches: its shell and its jobs. A
    /// program that made a session of its own, another terminal and this process
    /// go on.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sessions_end_reaches_its_own_processes_alone() {
        /// A shell with a job, and with a program in a session of its own, by
        /// the pids of those two.
        async fn a_shell_with_a_job() -> (PtyProcess, [libc::pid_t; 2]) {
            const RUNS: &str = "set -m; sleep 300 & echo job $! .; \
                setsid sh -c 'echo own $$ .; exec sleep 300' & wait";
            let size = WinSize { cols: 80, rows: 24 };
            let mut pty = PtyProcess::spawn(Some(RUNS), "xterm", size, &crate::exec::RunAs::Daemon)
                .await
                .expect("a shell");
            let mut said = String::new();
            let mut buf = [0u8; 1024];
            let pids = loop {
                let pid = |what: &str| {
                    let (_, after) = said.split_once(what)?;
                    after.split_once(" .")?.0.trim().parse().ok()
                };
                if let (Some(job), Some(own)) = (pid("job "), pid("own ")) {
                    break [job, own];
                }
                let n = tokio::time::timeout(Duration::from_secs(20), pty.read(&mut buf))
                    .await
                    .expect("the shell says its pids")
                    .unwrap();
                said.push_str(&String::from_utf8_lossy(&buf[..n]));
            };
            (pty, pids)
        }

        /// Whether `pid` runs: it is there, and not a zombie.
        fn runs(pid: libc::pid_t) -> bool {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        }

        let (mut ended, [job, own]) = a_shell_with_a_job().await;
        let (mut stays, [its_job, its_own]) = a_shell_with_a_job().await;
        let (shell, other) = (ended.leader().unwrap(), stays.leader().unwrap());
        let mut members = session_members(shell);
        members.sort_unstable();
        let mut expected = vec![shell, job];
        expected.sort_unstable();
        assert_eq!(members, expected);

        ended.end(true).await;
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while (runs(shell) || runs(job)) && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!runs(shell) && !runs(job), "the session's own ended");
        for (what, pid) in [
            ("a session of its own", own),
            ("another terminal's shell", other),
            ("its job", its_job),
        ] {
            assert!(runs(pid), "{what} goes on");
        }

        stays.end(true).await;
        for pid in [own, its_own] {
            // SAFETY: a plain `kill(2)` on a `sleep` this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    /// The geometry asked for is the geometry the terminal reports — this is
    /// what `stty size` inside the session reads.
    #[tokio::test]
    async fn a_session_sees_the_geometry_it_was_given() {
        let mut pty = PtyProcess::spawn(
            Some("stty size"),
            "xterm",
            WinSize {
                cols: 132,
                rows: 43,
            },
            &crate::exec::RunAs::Daemon,
        )
        .await
        .expect("a pty session");

        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match pty.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        let _ = pty.wait().await;
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains("43 132"),
            "the session should see 43 rows by 132 cols, got {text:?}"
        );
    }

    /// The whole point of the module: output arrives as it is produced, and the
    /// session ends cleanly when the shell exits.
    #[tokio::test]
    async fn a_session_streams_output_and_reports_its_exit_status() {
        let mut pty = PtyProcess::spawn(
            Some("echo hello-from-the-tty; exit 7"),
            "xterm",
            WinSize { cols: 80, rows: 24 },
            &crate::exec::RunAs::Daemon,
        )
        .await
        .expect("a pty session");

        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match pty.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        assert!(
            String::from_utf8_lossy(&out).contains("hello-from-the-tty"),
            "expected the command's output, got {:?}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(pty.wait().await, 7, "the shell's exit code must survive");
    }

    /// Input written to the handle reaches the shell's stdin. Proves the two
    /// halves can be driven from separate tasks, which is how a real session
    /// runs.
    #[tokio::test]
    async fn keystrokes_written_to_the_handle_reach_the_shell() {
        let mut pty = PtyProcess::spawn(
            None,
            "xterm",
            WinSize { cols: 80, rows: 24 },
            &crate::exec::RunAs::Daemon,
        )
        .await
        .expect("a pty session");
        let handle = pty.handle();

        handle
            .write_all(b"echo marker-9271\nexit\n")
            .await
            .expect("writing to the terminal");

        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match pty.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        let _ = pty.wait().await;
        assert!(
            String::from_utf8_lossy(&out).contains("marker-9271"),
            "the shell should have run what we typed, got {:?}",
            String::from_utf8_lossy(&out)
        );
    }

    /// Resizing a live terminal is accepted; a session that outlives a client
    /// window change must not fail.
    #[tokio::test]
    async fn a_live_terminal_can_be_resized() {
        let mut pty = PtyProcess::spawn(
            None,
            "xterm",
            WinSize { cols: 80, rows: 24 },
            &crate::exec::RunAs::Daemon,
        )
        .await
        .expect("a pty session");
        pty.handle()
            .resize(WinSize {
                cols: 200,
                rows: 60,
            })
            .expect("resizing a live terminal");
        pty.kill_group();
        let _ = pty.wait().await;
    }

    /// The PTY path refuses what every other execution path refuses, for the
    /// same reason and in the same words — one identity model, not two.
    /// `console_user` with nobody at the screen (FR-97 P5a) is the refusal
    /// every CI runner meets; a desktop running the tests as the person at it
    /// can honour it, so there this test proves nothing and says so.
    #[tokio::test]
    async fn the_identity_rules_are_the_same_ones_exec_enforces() {
        let who = crate::exec::RunAs::ConsoleUser;
        let mut probe = tokio::process::Command::new("/bin/true");
        let Err(exec_says) = crate::exec::apply_run_as(&mut probe, &who).await else {
            eprintln!("skipped: someone is at this machine's screen, so console_user can run");
            return;
        };
        let err = PtyProcess::spawn(None, "xterm", WinSize { cols: 80, rows: 24 }, &who)
            .await
            .expect_err("the pty must refuse what exec refuses");
        assert_eq!(err, exec_says, "the same refusal, in the same words");
        assert!(
            err.contains("console_user"),
            "the refusal must name the mode, got {err:?}"
        );
    }

    /// What a session's descriptors reach. The daemon's own ends of a pty are
    /// close-on-exec, so no program it starts holds a session's terminal, and
    /// a session's shell keeps its terminal on 0-2 and nothing else.
    mod descriptors {
        use super::*;
        use crate::exec::RunAs;

        fn cloexec(fd: RawFd) -> bool {
            // SAFETY: F_GETFD on a number; one that is not open answers -1.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            flags >= 0 && flags & libc::FD_CLOEXEC != 0
        }

        /// `/dev/null`, opened WITHOUT close-on-exec: a descriptor some other
        /// part of the daemon left inheritable.
        fn inheritable_dev_null() -> OwnedFd {
            // SAFETY: a NUL-terminated path; the result is checked before use.
            let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            assert!(fd >= 0, "open /dev/null: {}", io::Error::last_os_error());
            // SAFETY: `fd` was just returned by open and is owned by nothing else.
            unsafe { OwnedFd::from_raw_fd(fd) }
        }

        const SIZE: WinSize = WinSize { cols: 80, rows: 24 };

        /// Run `script` as a session's command; what its terminal printed.
        async fn session_output(script: &str) -> String {
            let mut pty = PtyProcess::spawn(Some(script), "xterm", SIZE, &RunAs::Daemon)
                .await
                .expect("a pty session");
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match pty.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
            let _ = pty.wait().await;
            String::from_utf8_lossy(&out).into_owned()
        }

        #[test]
        fn both_ends_of_a_new_pty_are_close_on_exec() {
            let (master, slave) = open_pty(SIZE).expect("a pty pair");
            assert!(cloexec(master.as_raw_fd()), "the master");
            assert!(cloexec(slave.as_raw_fd()), "the slave");
        }

        /// A descriptor the daemon holds without close-on-exec does not reach
        /// a session's shell: the shell sweeps everything above stderr.
        #[tokio::test]
        async fn a_session_s_shell_does_not_inherit_a_stray_descriptor() {
            let stray = inheritable_dev_null();
            let n = stray.as_raw_fd();
            let out = session_output(&format!(
                "if [ -e /dev/fd/{n} ]; then echo FD-OPEN; else echo FD-CLOSED; fi"
            ))
            .await;
            drop(stray);
            assert!(
                out.contains("FD-CLOSED") && !out.contains("FD-OPEN"),
                "the shell must not hold fd {n}: {out:?}"
            );
        }

        /// `(fd, target)` for every descriptor `pid` holds.
        #[cfg(target_os = "linux")]
        fn fd_targets(pid: u32) -> Vec<(i32, String)> {
            let dir = format!("/proc/{pid}/fd");
            let mut held = Vec::new();
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir}: {e}")) {
                let entry = entry.expect("a /proc fd entry");
                let Ok(fd) = entry.file_name().to_string_lossy().parse::<i32>() else {
                    continue;
                };
                if let Ok(target) = std::fs::read_link(entry.path()) {
                    held.push((fd, target.to_string_lossy().into_owned()));
                }
            }
            held
        }

        /// A pty master, under either devpts layout.
        #[cfg(target_os = "linux")]
        fn is_master(target: &str) -> bool {
            target == "/dev/ptmx" || target == "/dev/pts/ptmx"
        }

        /// While a session is open, a program the daemon starts with no sweep
        /// of its own holds neither end of that session's terminal.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_plain_child_started_during_a_session_holds_no_pty() {
            let mut session = PtyProcess::spawn(Some("sleep 30"), "xterm", SIZE, &RunAs::Daemon)
                .await
                .expect("a pty session");
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("a plain child");
            let held = fd_targets(child.id());
            let _ = child.kill();
            let _ = child.wait();
            session.kill_group();
            let _ = session.wait().await;
            let ptys: Vec<_> = held
                .iter()
                .filter(|(_, t)| is_master(t) || t.starts_with("/dev/pts/"))
                .collect();
            assert!(ptys.is_empty(), "the plain child holds {ptys:?}");
        }

        /// A second session's shell holds its own terminal on 0-2 and nothing
        /// else: no master, of its own or of the session already open.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_second_session_holds_nothing_of_the_first() {
            let mut first = PtyProcess::spawn(Some("sleep 30"), "xterm", SIZE, &RunAs::Daemon)
                .await
                .expect("the first session");
            let listing = session_output("ls -l /proc/self/fd").await;
            first.kill_group();
            let _ = first.wait().await;
            let mut seen = 0;
            for line in listing.lines() {
                let Some((lhs, target)) = line.trim_end().split_once(" -> ") else {
                    continue;
                };
                let fd: i32 = lhs
                    .rsplit(' ')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| panic!("no fd number in {line:?}"));
                seen += 1;
                assert!(!is_master(target), "fd {fd} is a pty master:\n{listing}");
                if target.starts_with("/dev/pts/") {
                    assert!((0..=2).contains(&fd), "fd {fd} is a terminal:\n{listing}");
                }
            }
            assert!(seen >= 3, "no listing came back:\n{listing}");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn the_slave_opened_by_its_path_is_close_on_exec() {
            let (master, _slave) = open_pty(SIZE).expect("a pty pair");
            let slave = open_slave_by_path(&master).expect("the slave, by its path");
            assert!(cloexec(slave.as_raw_fd()));
        }
    }
}
