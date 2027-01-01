// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-99 P3 — lock this computer when the last remote session ends.
//!
//! The owner's `lock_on_end` (`never` by default, `auto`, `always`; a fresh
//! Windows service install is written with `auto`, FR-99 decision 3) is read at
//! each session's START, together with what `auto` needs from that moment: was
//! the screen locked, and was anybody at the computer. The decision is kept per
//! session and applied when the LAST live session ends, whatever ended it.
//! Locking under a second controller who is still working would be a fault,
//! not a policy.
//!
//! | policy | the session began… | when the last session ends |
//! |---|---|---|
//! | `never` | — | nothing |
//! | `auto` | on a locked screen, or with nobody at the computer | lock |
//! | `auto` | unlocked, with someone at it | nothing |
//! | `always` | — | lock |
//!
//! #4853 — WHEN it locks: at once after an end somebody or something made (the
//! viewer's Disconnect, the person's, an admin's, a limit, a stop), and after a
//! DROP (the peer, the socket or the picture was lost) only when its controller
//! is not back within [`GRACE`]. Who comes back, what else ends that wait and
//! how a drop is told from an end: [`grace`].
//!
//! `auto` restores what was found at the start. A person who unlocked the
//! computer during the session is locked out at its end and signs in again:
//! nothing here can tell their input from the controller's without the hooks
//! FR-92 bans.
//!
//! The mechanisms, from this process (the console worker):
//! - Windows: `LockWorkStation()`. For a service install the worker is SYSTEM
//!   in the console session; FR-99's P0 showed the call locks from there
//!   (2026-10-15). For a per-user install it is the person's own process.
//! - Linux: `loginctl lock-session` on seat0's active session, and for a lock
//!   that waited on the one that was active when its wait began ([`Target`]).
//! - macOS: none yet. The setting is accepted, and an end that should lock
//!   says it could not.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::LockOnEnd;
use tracing::{info, warn};

mod grace;

use grace::{Began, Fell, Keeper, Meets, Target};
pub use grace::{Controller, End, GRACE, Held, Settling, by_server};

/// No local input for this long reads as nobody at the computer.
pub const UNATTENDED_AFTER: Duration = Duration::from_secs(5 * 60);

/// What `auto` reads at a session's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Found {
    /// The screen was locked (or on the secure desktop).
    pub locked: bool,
    /// Nobody had used the computer for [`UNATTENDED_AFTER`].
    pub unattended: bool,
}

/// Should this session's end lock the computer?
pub fn wants_lock(policy: LockOnEnd, found: Found) -> bool {
    match policy {
        LockOnEnd::Never => false,
        LockOnEnd::Always => true,
        LockOnEnd::Auto => found.locked || found.unattended,
    }
}

// ── The owner's policy ──────────────────────────────────────────────────────

static POLICY: AtomicU8 = AtomicU8::new(0);

fn to_u8(p: LockOnEnd) -> u8 {
    match p {
        LockOnEnd::Never => 0,
        LockOnEnd::Auto => 1,
        LockOnEnd::Always => 2,
    }
}

/// Seed (at start-up) or re-seed (after a LOCAL `ConfigSet`) the owner's
/// `lock_on_end`. The next session's start reads it; a session already live
/// keeps the decision taken at its own start.
pub fn set_device_policy(p: LockOnEnd) {
    POLICY.store(to_u8(p), Ordering::Release);
}

/// The owner's policy, as it is now.
pub fn device_policy() -> LockOnEnd {
    match POLICY.load(Ordering::Acquire) {
        1 => LockOnEnd::Auto,
        2 => LockOnEnd::Always,
        _ => LockOnEnd::Never,
    }
}

// ── The server's ask (P3b) ──────────────────────────────────────────────────

/// Whether a server's ask may reach this install, so whether it advertises
/// `lock-on-end`: it has a way to lock, AND the lock can be lifted remotely
/// afterwards. That is the Windows service (its worker is SYSTEM in the
/// console session and reaches the secure desktop) and the Linux root daemon.
/// A per-user install's worker cannot reach the secure desktop, so a lock an
/// admin asked for would leave every later session at a padlock nobody can
/// lift remotely: such an install never advertises it, and the audit records
/// the ask as not enforced. The owner's own `lock_on_end` stays theirs on any
/// install. Read once per process.
pub fn can_honour_ask() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(system_install)
}

#[cfg(all(target_os = "windows", feature = "system-context"))]
fn system_install() -> bool {
    use crate::system_context::worker_role::{WorkerRole, probe_self};
    matches!(probe_self(), Ok(WorkerRole::SystemContext))
}

#[cfg(all(target_os = "windows", not(feature = "system-context")))]
fn system_install() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn system_install() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn system_install() -> bool {
    false
}

/// The policy a session runs under: the owner's own, or stricter where the
/// device's access policy asked for stricter (`Request.lock_on_end`). Never
/// looser: the owner's setting is the floor.
pub fn effective_policy(device: LockOnEnd, ask: Option<LockOnEnd>) -> LockOnEnd {
    ask.map_or(device, |a| device.stricter(a))
}

// ── The session's start (FR-164) ────────────────────────────────────────────

/// What a session's start decides with, read before it goes live: the policy
/// it runs under, its ask (P3b) and, under `auto`, what was found then, with
/// the lock reading's words: what was read (`locked`, `secure_desktop`,
/// `unlocked`, `unknown`) and which reading answered (`wts`, `desktop`,
/// `hint`, `none`); `-` when nothing was read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Start {
    policy: LockOnEnd,
    ask: Option<LockOnEnd>,
    found: Found,
    lock: &'static str,
    source: &'static str,
    /// #4853 — whose session it is; `None` for nobody a grace could wait for.
    who: Option<Controller>,
    /// #4853 — read while a grace ran for this same controller.
    in_grace: bool,
}

/// Nothing read: only `auto` reads anything at a session's start.
const NOT_READ: (Found, &str, &str) = (
    Found {
        locked: false,
        unattended: false,
    },
    "-",
    "-",
);

impl Start {
    /// Read on this thread, for a session that went live with nothing read
    /// before it (the curtain's field check and the tests show a session
    /// directly); it carries no ask.
    fn read_here() -> Start {
        let policy = device_policy();
        let (found, lock, source) = if policy == LockOnEnd::Auto {
            probe_found()
        } else {
            NOT_READ
        };
        Start {
            policy,
            ask: None,
            found,
            lock,
            source,
            who: None,
            in_grace: false,
        }
    }
}

/// What `auto` needs at a session's start, under `policy`. FR-164 P2a — on
/// Windows the lock is `auto`'s kind's one read in flight in `lock_state`
/// ([`read_in_flight`]), and presence's tracker reads who is at the computer
/// from it; elsewhere the reading runs through `spawn_blocking`
/// ([`read_off_runtime`]): logind's hint on Linux, a Mac's own, not WTS.
async fn read_auto(policy: LockOnEnd) -> (Found, &'static str, &'static str) {
    #[cfg(target_os = "windows")]
    {
        read_in_flight(
            policy,
            crate::lock_state::READ_BOUND,
            crate::lock_state::locked_or_secure_soon(crate::lock_state::Caller::LockOnEnd),
            found_with,
        )
        .await
    }
    #[cfg(not(target_os = "windows"))]
    {
        read_off_runtime(policy, crate::lock_state::READ_BOUND, probe_found).await
    }
}

/// FR-164 P2a — `auto`'s reading at a session's start on Windows: the lock
/// through `read`, `auto`'s kind's one read in flight, joined by every start
/// that reads meanwhile, which waits `bound` at most and holds no thread while
/// it waits; then what was found from that lock (`found`). Nothing is read
/// under `never` or `always`: `read` is never polled. A reading past its
/// bound, or whose probe panicked, is nothing answered (D3): read as locked,
/// so `auto` locks at the end, and each start says so, as
/// [`read_off_runtime`] does. So is a start whose kind is at its cap of
/// readings past their ceiling, which starts none: the cap says so, once per
/// run, and the start adds no line of its own.
#[cfg(any(target_os = "windows", test))]
async fn read_in_flight<R>(
    policy: LockOnEnd,
    bound: Duration,
    read: R,
    found: impl FnOnce(crate::lock_state::LockedOrSecure) -> (Found, &'static str, &'static str),
) -> (Found, &'static str, &'static str)
where
    R: std::future::Future<Output = crate::lock_state::Came<crate::lock_state::LockedOrSecure>>,
{
    use crate::lock_state::Came;
    if policy != LockOnEnd::Auto {
        return NOT_READ;
    }
    match read.await {
        Came::Answer(lock) => found(lock),
        Came::Panicked => {
            warn!(
                "lock_on_end: the lock reading at a session's start did not return; read as nothing answered"
            );
            nothing_answered()
        }
        Came::Late => {
            warn!(
                bound_ms = bound.as_millis() as u64,
                caller = ?crate::lock_state::Caller::LockOnEnd,
                "lock_on_end: the lock reading at a session's start did not return within its bound; read as nothing answered"
            );
            nothing_answered()
        }
        Came::Capped => nothing_answered(),
    }
}

/// What `auto` needs at a session's start, read under `policy` through
/// `probe`: nothing under `never` or `always`, and under `auto` through
/// `spawn_blocking`, waited for `bound` at most. The reading asks WTS
/// (loginctl on Linux), which can answer slowly while sessions change: a
/// runtime worker thread must not wait on it, and the signalling loop that
/// awaits this waits no longer than `bound`. A reading that did not return in
/// time, or at all (its probe panicked), is nothing answered (D3): read as
/// locked, so `auto` locks at the end. One past the bound is left to finish
/// on its own: its handle drops with the timeout. FR-164 P2a — off Windows;
/// Windows reads through [`read_in_flight`].
#[cfg(any(not(target_os = "windows"), test))]
async fn read_off_runtime<F>(
    policy: LockOnEnd,
    bound: Duration,
    probe: F,
) -> (Found, &'static str, &'static str)
where
    F: FnOnce() -> (Found, &'static str, &'static str) + Send + 'static,
{
    if policy != LockOnEnd::Auto {
        return NOT_READ;
    }
    match tokio::time::timeout(bound, tokio::task::spawn_blocking(probe)).await {
        Ok(Ok(read)) => read,
        Ok(Err(e)) => {
            warn!(error = %e, "lock_on_end: the lock reading at a session's start did not return; read as nothing answered");
            nothing_answered()
        }
        Err(_) => {
            warn!(
                bound_ms = bound.as_millis() as u64,
                caller = ?crate::lock_state::Caller::LockOnEnd,
                "lock_on_end: the lock reading at a session's start did not return within its bound; read as nothing answered"
            );
            nothing_answered()
        }
    }
}

/// Nothing answered at a session's start (D3), as `auto` reads it: locked, so
/// the end locks.
fn nothing_answered() -> (Found, &'static str, &'static str) {
    let lock = crate::lock_state::LockedOrSecure::UNREAD;
    (
        found_from(lock, None),
        lock.state_word(),
        lock.source_word(),
    )
}

/// Each session's start, from its request until it goes live.
fn starts() -> &'static Mutex<HashMap<ObjectId, Start>> {
    static STARTS: OnceLock<Mutex<HashMap<ObjectId, Start>>> = OnceLock::new();
    STARTS.get_or_init(Default::default)
}

/// Read a session's start before it goes live, with its ask (`None` asks
/// nothing) and whose it is. The async caller awaits the reading here, and the
/// session's start ([`session_started`]) takes what it found, synchronously
/// with the session going live, so no end can come between the two. A second
/// read for the same session replaces the first; an end before the session
/// went live drops it.
///
/// #4853 — read before the session's answer leaves, so a lock that waits for
/// ANOTHER controller falls here, before this one sees the screen
/// ([`start_after`]).
pub async fn read_start(session: ObjectId, ask: Option<LockOnEnd>, who: Option<Controller>) {
    let policy = effective_policy(device_policy(), ask);
    let start = start_after(
        keeper(),
        LOCK_FIRST_BOUND,
        (policy, ask, who),
        reads_locked,
        read_auto(policy),
    )
    .await;
    stash(session, start);
}

/// How long another controller's start waits for the lock that falls first:
/// for the call, and then for the console to read locked.
const LOCK_FIRST_BOUND: Duration = Duration::from_secs(2);

/// Whether the session that was just locked reads locked: the one `left`
/// names, or the console's.
async fn reads_locked(left: Target) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(id) = left {
        let hint = move || linux_session_hint(&id, "LockedHint");
        return tokio::task::spawn_blocking(hint).await.unwrap_or(false);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = left;
    read_auto(LockOnEnd::Auto).await.0.locked
}

/// [`read_start`], with what it reads handed in: `read` is what `auto` needs,
/// and `reads_locked` says whether the session that was locked reads so now.
/// Where another controller's lock did not fall it is still owed: this start
/// counts as read in the grace, and its session's end locks.
async fn start_after<L, F, R>(
    keeper: &Arc<Keeper>,
    bound: Duration,
    (policy, ask, who): (LockOnEnd, Option<LockOnEnd>, Option<Controller>),
    reads_locked: L,
    read: R,
) -> Start
where
    L: Fn(Target) -> F,
    F: std::future::Future<Output = bool>,
    R: std::future::Future<Output = (Found, &'static str, &'static str)>,
{
    let in_grace = match keeper.meets(who.as_ref()) {
        Meets::None => false,
        Meets::Own => true,
        Meets::Other(left) => !lock_first(keeper, left, bound, reads_locked).await,
    };
    let (found, lock, source) = read.await;
    Start {
        policy,
        ask,
        found,
        lock,
        source,
        who,
        in_grace,
    }
}

fn stash(session: ObjectId, start: Start) {
    starts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session, start);
}

fn take_start(session: &ObjectId) -> Option<Start> {
    starts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(session)
}

/// #4853 — the lock another controller's grace held back, taken before this
/// session goes on: the call, off the runtime's threads, and then the session
/// it locked (`left`) reading locked, since `LockWorkStation` returns before
/// the screen is. Both inside `bound`. A lock that is slower goes on by itself,
/// and one that failed says so ([`Keeper::take`]): the session is not held up
/// for either. `false` for both: nobody saw it fall. One whose session has
/// signed out has nothing left to fall on.
async fn lock_first<L, F>(
    keeper: &Arc<Keeper>,
    left: Target,
    bound: Duration,
    reads_locked: L,
) -> bool
where
    L: Fn(Target) -> F,
    F: std::future::Future<Output = bool>,
{
    let until = tokio::time::Instant::now() + bound;
    let call = tokio::task::spawn_blocking({
        let keeper = Arc::clone(keeper);
        let left = left.clone();
        move || keeper.take(left, None, "another_controller")
    });
    let fell = async {
        match call.await.ok().flatten() {
            None => return false,
            Some(Fell::SignedOut) => return true,
            Some(Fell::Locked) => {}
        }
        while !reads_locked(left.clone()).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    };
    tokio::time::timeout_at(until, fell).await.unwrap_or_else(|_| {
        warn!(
            bound_ms = bound.as_millis() as u64,
            "lock_on_end: the computer did not read locked within the bound; another controller's session goes on"
        );
        false
    })
}

// ── Which end locks (#4853: `grace`) ────────────────────────────────────────

fn keeper() -> &'static Arc<Keeper> {
    static KEEPER: OnceLock<Arc<Keeper>> = OnceLock::new();
    KEEPER.get_or_init(|| Keeper::new(GRACE, Arc::new(session_shown), Arc::new(lock_now)))
}

/// #4853 — the kill switch as this process resolves it, in one place:
/// `ROOMLERD_LOCK_ON_END_GRACE` when set (`0`, `false`, `no` or `off` switch it
/// off), else the device's `lock_on_end_grace`, else on.
pub fn grace_setting(env: Option<&str>, device: Option<bool>) -> bool {
    match env {
        Some(v) => tunnel_core::env::flag_value(Some(v), true),
        None => device.unwrap_or(true),
    }
}

/// Seed the switch at start, and re-seed it after a local `ConfigSet` of the
/// key. Off takes a lock that waits, and every end locks at once, as before
/// #4853. The variable is read directly, as `lock_state::adopt_from_session`
/// reads its own. A change is logged.
pub fn adopt_grace(device: Option<bool>) {
    let env = tunnel_core::env::node_env("LOCK_ON_END_GRACE");
    let on = grace_setting(env.as_deref(), device);
    if keeper().is_on() != on {
        info!(
            lock_on_end_grace = on,
            from_env = env.is_some(),
            "lock_on_end: {}",
            if on {
                "after a dropped session the lock waits for its controller"
            } else {
                "every end locks at once, as before #4853 (the kill switch)"
            }
        );
    }
    keeper().set_on(on);
}

/// Whether a dropped session's lock waits, as the switch reads now.
pub fn grace_on() -> bool {
    keeper().is_on()
}

/// The process is stopping: a lock that waits is taken now, and no drop from
/// here on waits. The stop waits for the lock, a second at most.
pub fn note_stopping() {
    keeper().stop().wait(LEAVE_BOUND);
}

/// The process is about to exit with no stop (`why` names the exit): a lock
/// that waits is taken first.
pub fn before_exit(why: &'static str) {
    keeper().settle(why).wait(LEAVE_BOUND);
}

/// How long a process about to end waits for a lock on its way.
const LEAVE_BOUND: Duration = Duration::from_secs(1);

/// The computer goes to sleep (`true`): a lock that waits is taken now, and
/// until it woke (`false`) no drop waits.
pub fn asleep(asleep: bool) -> Settling {
    keeper().sleep(asleep)
}

// ── The production hooks (the indicator's show and hide) ────────────────────

/// The session went live: its policy (the owner's, made stricter by the
/// session's ask, if any) and what `auto` needs, as read before it went live
/// ([`read_start`]), or read now when nothing was. The decision is recorded
/// here, synchronously with the session going live.
pub fn session_started(session: ObjectId) {
    let Start {
        policy,
        ask,
        found,
        lock,
        source,
        who,
        in_grace,
    } = take_start(&session).unwrap_or_else(Start::read_here);
    // FR-164 — with the lock reading's words (`lock=`, `source=`; [`Start`]).
    if policy != LockOnEnd::Never {
        info!(%session, ?policy, ?ask, locked = found.locked, unattended = found.unattended,
            lock = %lock, source = %source, in_grace,
            locks_at_end = in_grace || wants_lock(policy, found), "lock_on_end: decided at the session's start");
    }
    let began = Began {
        who,
        policy,
        found,
        in_grace,
    };
    keeper().started(session, began);
}

/// #4853 — the session's peer connected: its controller is back, if the lock
/// waits for them.
pub fn session_connected(session: ObjectId) {
    keeper().connected(session);
}

/// #5512 — whether a remote-control session of any kind is open here: its peer
/// has connected, and it has not ended. Of this process, which is the one that
/// serves the sessions and reads who is at the screen (on a supervised Mac the
/// GUI worker). Presence asks with its tracker held, so that two of its readers
/// cannot be told in the wrong order: nothing asks presence with the keeper held.
pub fn in_session() -> bool {
    keeper().in_session()
}

/// FR-164 — what `auto` found, from one lock reading and presence's tracker.
/// The lock as every caller reads it: locked, or input on a secure desktop
/// (`lock_state::console_lock_or_secure_desktop`); when nothing could answer
/// (D3), as locked, so the end locks. Nobody at the computer: no PERSON's
/// input for [`UNATTENDED_AFTER`] ([`unattended`]).
fn found_from(lock: crate::lock_state::LockedOrSecure, person_ms_ago: Option<u64>) -> Found {
    Found {
        locked: lock.held().unwrap_or(true),
        unattended: unattended(person_ms_ago),
    }
}

/// FR-164 AC3 — nobody at the computer: presence's tracker last saw a
/// person's input at least [`UNATTENDED_AFTER`] ago. The session's idle clock
/// moves for the controller's injections and for keep busy's own moves too;
/// the tracker explains those, so neither is a person here. No person's input
/// known (the idle clock could not be read) is never an empty chair.
fn unattended(person_ms_ago: Option<u64>) -> bool {
    person_ms_ago.is_some_and(|ago| ago >= UNATTENDED_AFTER.as_millis() as u64)
}

/// The session ended, by whatever path, `how` as the caller knows it. Locks
/// when this was the last live session and the decisions say so, on a thread
/// of its own: the OS call may take a moment, and the session's teardown must
/// not wait on it.
pub fn session_ended(session: ObjectId, how: End) {
    // A start read for a session that ended before it went live goes with it.
    let _ = take_start(&session);
    keeper().ended(session, how);
}

/// A session that never went live (its answer never left).
pub fn session_aborted(session: ObjectId) {
    let _ = take_start(&session);
    keeper().forget(session);
}

// ── The platform ────────────────────────────────────────────────────────────

/// What `auto` found at the start, with the lock reading's words. FR-164 —
/// one reading through presence: the lock as every caller reads it, and the
/// idle from presence's tracker, which tells a person's input from the
/// machine's (AC3).
#[cfg(target_os = "windows")]
fn probe_found() -> (Found, &'static str, &'static str) {
    match crate::presence::read_as(crate::lock_state::Caller::LockOnEnd) {
        Some(r) => (
            found_from(r.lock, r.person_ms_ago),
            r.lock.state_word(),
            r.lock.source_word(),
        ),
        // Presence samples on every Windows host; nothing read is nothing
        // found.
        None => (Found::default(), "-", "-"),
    }
}

/// FR-164 P2a — Windows: what `auto` found from a lock read in flight
/// ([`read_in_flight`]), with presence's tracker, which tells a person's
/// input from the machine's (AC3).
#[cfg(target_os = "windows")]
fn found_with(lock: crate::lock_state::LockedOrSecure) -> (Found, &'static str, &'static str) {
    let r = crate::presence::read_with(lock);
    (
        found_from(r.lock, r.person_ms_ago),
        r.lock.state_word(),
        r.lock.source_word(),
    )
}

#[cfg(all(target_os = "windows", not(test)))]
fn lock_now(_: Option<&str>) -> Result<Fell, String> {
    use windows_sys::Win32::System::Shutdown::LockWorkStation;
    // SAFETY: no arguments; fails (FALSE) where there is no interactive
    // session to lock, which is reported, never retried.
    if unsafe { LockWorkStation() } != 0 {
        Ok(Fell::Locked)
    } else {
        Err(format!(
            "LockWorkStation failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// seat0's active session, as logind names it.
#[cfg(target_os = "linux")]
pub(crate) fn linux_active_session() -> Option<String> {
    let out = std::process::Command::new("loginctl")
        .args(["show-seat", "seat0", "--property=ActiveSession", "--value"])
        .output()
        .ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !id.is_empty()).then_some(id)
}

/// The session the screen shows now, for a lock that waits (#4853): seat0's
/// active one on Linux. `None` on Windows, whose lock is this process's own
/// session's, on macOS, and in a cell.
fn session_shown() -> Option<String> {
    #[cfg(all(target_os = "linux", not(test)))]
    {
        linux_active_session()
    }
    #[cfg(not(all(target_os = "linux", not(test))))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_session_hint(id: &str, property: &str) -> bool {
    std::process::Command::new("loginctl")
        .args([
            "show-session",
            id,
            &format!("--property={property}"),
            "--value",
        ])
        .output()
        .ok()
        .is_some_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "yes")
}

#[cfg(target_os = "linux")]
fn probe_found() -> (Found, &'static str, &'static str) {
    let found = match linux_active_session() {
        Some(id) => Found {
            locked: linux_session_hint(&id, "LockedHint"),
            unattended: linux_session_hint(&id, "IdleHint"),
        },
        // No active graphical session: nobody is at it.
        None => Found {
            locked: false,
            unattended: true,
        },
    };
    // FR-164 — logind's hint answered.
    let lock = crate::lock_state::LockedOrSecure::hint(found.locked);
    (found, lock.state_word(), lock.source_word())
}

#[cfg(all(target_os = "linux", not(test)))]
fn lock_now(left: Option<&str>) -> Result<Fell, String> {
    lock_session(left, linux_active_session, |args| {
        let out = std::process::Command::new("loginctl")
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    })
}

/// Lock `left`, the session a dropped one left (#4853), or, given none, the
/// one the screen shows (`shown`), through `loginctl`, which gives what the call
/// printed, or why it failed. Never the one the screen shows in place of
/// `left`: that is somebody else's. logind forgets a session that signed out,
/// or keeps it `closing` while a process of it runs, and takes its lock then
/// for nothing.
#[cfg(any(target_os = "linux", test))]
fn lock_session(
    left: Option<&str>,
    shown: impl FnOnce() -> Option<String>,
    loginctl: impl Fn(&[&str]) -> Result<String, String>,
) -> Result<Fell, String> {
    let id = match left {
        Some(id) => {
            let state = loginctl(&["show-session", id, "--property=State", "--value"]);
            if state.is_ok_and(|s| s == "closing") {
                return Ok(Fell::SignedOut);
            }
            id.to_owned()
        }
        None => shown().ok_or("seat0 has no active session to lock")?,
    };
    match loginctl(&["lock-session", &id]) {
        Ok(_) => Ok(Fell::Locked),
        Err(e) if left.is_some() && e.contains("No session") => Ok(Fell::SignedOut),
        Err(e) => Err(format!("loginctl lock-session {id}: {e}")),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn probe_found() -> (Found, &'static str, &'static str) {
    (Found::default(), "-", "-")
}

#[cfg(not(any(target_os = "windows", target_os = "linux", test)))]
fn lock_now(_: Option<&str>) -> Result<Fell, String> {
    Err("locking the screen is not supported on this platform yet".into())
}

/// A cell never locks the machine it runs on: a session's end in a cell (the
/// indicator's cells end theirs) takes this stand-in, which locks nothing,
/// whatever the owner's policy reads while it runs (another cell sets it).
#[cfg(test)]
fn lock_now(_: Option<&str>) -> Result<Fell, String> {
    shipped_tests::lock_call();
    Ok(Fell::Locked)
}

#[cfg(test)]
mod shipped_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const LOCKED: Found = Found {
        locked: true,
        unattended: false,
    };
    const AWAY: Found = Found {
        locked: false,
        unattended: true,
    };
    const HERE: Found = Found {
        locked: false,
        unattended: false,
    };

    /// The table in this module's documentation, cell by cell.
    #[test]
    fn the_policy_and_what_was_found_decide() {
        use LockOnEnd::*;
        for found in [LOCKED, AWAY, HERE] {
            assert!(!wants_lock(Never, found), "{found:?}");
            assert!(wants_lock(Always, found), "{found:?}");
        }
        assert!(wants_lock(Auto, LOCKED));
        assert!(wants_lock(Auto, AWAY));
        assert!(!wants_lock(Auto, HERE));
    }

    /// FR-164 (D5) — `auto` finds the screen locked when the session this device
    /// shows reports a lock, and when input is on a secure desktop while it reads
    /// unlocked; when nothing could answer (D3), as locked, so the end locks.
    #[test]
    fn auto_finds_a_lock_a_secure_desktop_or_a_lock_it_cannot_read() {
        use crate::lock_state::{LockState, stand_in};
        let recent = Some(1_000);
        for (read, locked) in [
            (stand_in::wts(LockState::Locked), true),
            (stand_in::secure_desktop(), true),
            (stand_in::nothing(false), true),
            (stand_in::nothing(true), true),
            (stand_in::wts(LockState::Unlocked), false),
        ] {
            let found = found_from(read, recent);
            assert_eq!(found.locked, locked, "{read:?}");
            assert_eq!(wants_lock(LockOnEnd::Auto, found), locked, "{read:?}");
        }
    }

    /// FR-164 AC3 — `auto`'s idle is presence's: keep busy's own moves keep
    /// the session's idle clock moving, and still leave the console
    /// unattended; a person's input inside the window does not.
    #[test]
    fn keep_busy_s_moves_alone_leave_the_console_unattended() {
        use crate::lock_state::{LockState, stand_in};
        use crate::presence::Tracker;
        let minute = 60_000u32;
        let mut t = Tracker::default();
        // The first reading is a person's.
        t.observe(1_000, &[]);
        // Keep busy moves the pointer once a minute for six minutes.
        let mut tick = 1_000;
        for _ in 0..6 {
            tick += minute;
            t.observe(tick, &[None, Some(tick)]);
        }
        let now = tick + 10;
        let unlocked = stand_in::wts(LockState::Unlocked);
        let found = found_from(unlocked, t.person_ms_ago(now));
        assert!(found.unattended && !found.locked, "{found:?}");
        assert!(wants_lock(LockOnEnd::Auto, found));
        // Half a minute later a person touches the input: no machine input
        // explains it. A minute after that, someone is at the computer.
        t.observe(tick + minute / 2, &[None, Some(tick)]);
        let found = found_from(unlocked, t.person_ms_ago(tick + minute / 2 + minute));
        assert!(!found.unattended, "{found:?}");
        assert!(!wants_lock(LockOnEnd::Auto, found));
    }

    /// #5512 — nor does the controller's own input, whatever it sends next:
    /// one that Windows never gets leaves the one before it the controller's.
    #[test]
    fn a_controllers_late_notes_leave_the_console_unattended() {
        let mut seat = crate::presence::cells::Seat::with_a_person();
        for _ in 0..200 {
            seat.controller();
            seat.passes(300);
            seat.controller_in_vain();
            seat.passes(1_637);
        }
        let found = found_from(seat.lock(), seat.person_ms_ago());
        assert!(found.unattended && !found.locked, "{found:?}");
        assert!(wants_lock(LockOnEnd::Auto, found));
        // A person's touch still counts.
        seat.person();
        seat.passes(60_000);
        let found = found_from(seat.lock(), seat.person_ms_ago());
        assert!(!found.unattended, "{found:?}");
    }

    /// #5512 — a computer that nobody has touched for weeks is unattended, so
    /// the end of a session locks it, on both sides of the tick clock's end.
    /// Before, from day 25 to day 49 it was "attended" and stayed open.
    #[test]
    fn a_computer_left_alone_for_months_is_unattended() {
        let mut seat = crate::presence::cells::Seat::with_a_person();
        let mut wrong = Vec::new();
        seat.rests(110 * 24 * 3_600_000, |seat, gone| {
            let found = found_from(seat.lock(), seat.person_ms_ago());
            if gone >= 300_000 && !wants_lock(LockOnEnd::Auto, found) {
                wrong.push(gone / (24 * 3_600_000));
            }
        });
        wrong.dedup();
        assert_eq!(wrong, [0u64; 0], "days since the last touch");
    }

    /// #5512 — `auto` counts from the last touch, also from one that belonged
    /// to leaving: five minutes after it nobody is there, and not before.
    #[test]
    fn the_idle_time_counts_from_the_touch_that_left() {
        let mut seat = crate::presence::cells::Seat::with_a_person();
        seat.passes(400_000);
        seat.person();
        seat.locks();
        seat.passes(1_200);
        seat.person();
        for (after, unattended) in [(200_000, false), (100_000, true)] {
            seat.passes(after);
            let found = found_from(seat.lock(), seat.person_ms_ago());
            assert_eq!((found.unattended, found.locked), (unattended, true));
        }
        seat.controller_signs_in();
        let found = found_from(seat.lock(), seat.person_ms_ago());
        assert!(found.unattended && !found.locked, "{found:?}");
    }

    /// #5512 — somebody who signed in by face or finger is at the computer, so
    /// the end of a session does not lock it under their hands. After the
    /// controller's own sign-in nobody is, and it does.
    #[test]
    fn a_sign_in_without_a_touch_is_a_person_at_the_computer() {
        use crate::presence::cells::Seat;
        let mut seat = Seat::locked_for(600_000);
        seat.unlocks();
        seat.passes(2_000);
        let found = found_from(seat.lock(), seat.person_ms_ago());
        assert!(!found.unattended && !found.locked, "{found:?}");
        assert!(!wants_lock(LockOnEnd::Auto, found));

        let mut seat = Seat::locked_for(600_000);
        seat.controller_signs_in();
        let found = found_from(seat.lock(), seat.person_ms_ago());
        assert!(found.unattended && !found.locked, "{found:?}");
        assert!(wants_lock(LockOnEnd::Auto, found));
    }

    /// FR-164 AC3 — the window's edge, and no person's input known: never an
    /// empty chair.
    #[test]
    fn unattended_is_a_persons_input_older_than_the_window() {
        let window = UNATTENDED_AFTER.as_millis() as u64;
        assert!(unattended(Some(window)));
        assert!(unattended(Some(window + 1)));
        assert!(!unattended(Some(window - 1)));
        assert!(!unattended(None));
    }

    #[test]
    fn the_owner_policy_is_live() {
        set_device_policy(LockOnEnd::Always);
        assert_eq!(device_policy(), LockOnEnd::Always);
        set_device_policy(LockOnEnd::Auto);
        assert_eq!(device_policy(), LockOnEnd::Auto);
        set_device_policy(LockOnEnd::Never);
        assert_eq!(device_policy(), LockOnEnd::Never);
    }

    /// P3b — the server's ask tightens the owner's policy and never loosens
    /// it: the owner's setting is the floor.
    #[test]
    fn an_ask_can_only_tighten_the_owners_policy() {
        use LockOnEnd::*;
        for (device, ask, want) in [
            (Never, None, Never),
            (Never, Some(Auto), Auto),
            (Never, Some(Always), Always),
            (Auto, None, Auto),
            (Auto, Some(Never), Auto),
            (Auto, Some(Always), Always),
            (Always, Some(Never), Always),
            (Always, Some(Auto), Always),
        ] {
            assert_eq!(
                effective_policy(device, ask),
                want,
                "device {device:?}, ask {ask:?}"
            );
        }
    }

    /// P3b — a session's start, with its ask, waits for the session to go
    /// live and is taken there once; a later one replaces an earlier one, and
    /// an end before the session went live drops it. Each start is stashed as
    /// built here, so the cell never reads the owner's policy, which another
    /// cell sets while this one runs.
    #[test]
    fn a_sessions_start_is_taken_once() {
        let asked = |ask: Option<LockOnEnd>| Start {
            policy: effective_policy(LockOnEnd::Never, ask),
            ask,
            found: NOT_READ.0,
            lock: NOT_READ.1,
            source: NOT_READ.2,
            who: None,
            in_grace: false,
        };
        let always = Some(LockOnEnd::Always);
        let s = ObjectId::new();
        stash(s, asked(always));
        let start = take_start(&s).expect("stashed before the session went live");
        assert_eq!((start.policy, start.ask), (LockOnEnd::Always, always));
        assert_eq!((start.found, start.lock, start.source), NOT_READ);
        assert_eq!(take_start(&s), None, "taken once");
        stash(s, asked(always));
        stash(s, asked(None));
        assert_eq!(take_start(&s).map(|st| st.ask), Some(None), "replaced");
        stash(s, asked(always));
        session_aborted(s);
        assert_eq!(take_start(&s), None, "an aborted session's start goes");
        // Never started here, so this end has nothing to lock.
        stash(s, asked(always));
        session_ended(s, End::AtOnce);
        assert_eq!(take_start(&s), None, "an end before it went live drops it");
        // Another session's start is its own.
        let t = ObjectId::new();
        stash(t, asked(always));
        assert_eq!(take_start(&s), None);
        assert!(take_start(&t).is_some());
        // The session's start takes it (`never`: it wants no lock).
        let never = Start {
            policy: LockOnEnd::Never,
            ask: Some(LockOnEnd::Never),
            found: HERE,
            lock: "-",
            source: "-",
            who: None,
            in_grace: false,
        };
        stash(s, never);
        session_started(s);
        assert_eq!(take_start(&s), None, "the session's start took it");
        session_aborted(s);
    }

    /// #4853 — the kill switch, resolved in one place: the environment wins,
    /// then the device's key, then on.
    #[test]
    fn the_grace_is_on_unless_the_device_or_its_environment_says_off() {
        assert!(grace_setting(None, None));
        assert!(grace_setting(None, Some(true)));
        assert!(!grace_setting(None, Some(false)));
        for off in ["0", "false", "no", "off"] {
            assert!(!grace_setting(Some(off), Some(true)), "{off}");
        }
        assert!(grace_setting(Some("1"), Some(false)));
    }

    /// #4853 — the roads on which a lock that waits could be left behind, or a
    /// return missed, each through its one call: the peer that connected, the
    /// stop every way out of the run loop says first, the exits that have no
    /// stop (each before the routes' purge, which may take its time), and the
    /// computer's sleep.
    #[test]
    fn every_way_out_takes_a_lock_that_waits() {
        fn code(src: &str) -> String {
            let code = src.split("\nmod tests {").next().unwrap();
            code.split_whitespace().collect()
        }
        let count = |src: &str, needle: &str| code(src).matches(needle).count();
        let peer = include_str!("peer.rs");
        assert_eq!(
            count(peer, "crate::lock_on_end::session_connected(session_id)"),
            1
        );
        assert_eq!(
            count(include_str!("lib.rs"), "lock_on_end::note_stopping();"),
            1
        );
        for (src, purge) in [
            (
                include_str!("signaling.rs"),
                "\");crate::purge_exit_routes();",
            ),
            (
                include_str!("watchdog.rs"),
                "\");crate::purge_exit_routes_before_restart();",
            ),
        ] {
            assert_eq!(count(src, "crate::lock_on_end::before_exit("), 2);
            assert_eq!(count(src, purge), 2, "{purge}");
        }
        let sleep = include_str!("sleep_notice.rs");
        for asleep in ["asleep(true)", "asleep(false)"] {
            let call = format!("crate::lock_on_end::{asleep}");
            assert_eq!(count(sleep, &call), 1, "{call}");
        }
    }

    /// #4853 — what a start met, in order, and the screen it happened on.
    #[derive(Clone, Default)]
    struct Screen(Arc<Mutex<(Vec<&'static str>, bool)>>);

    impl Screen {
        fn did(&self, what: &'static str) {
            self.0.lock().unwrap().0.push(what);
        }
        fn lock(&self) {
            self.0.lock().unwrap().1 = true;
        }
        fn locked(&self) -> bool {
            self.0.lock().unwrap().1
        }
        fn order(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().0.clone()
        }
        /// A start read for `who` under `auto`, as [`read_start`] reads one.
        async fn start(&self, keeper: &Arc<Keeper>, bound: Duration, who: &Controller) -> Start {
            let screen = self;
            start_after(
                keeper,
                bound,
                (LockOnEnd::Auto, None, Some(who.clone())),
                |_| async move { screen.locked() },
                async {
                    screen.did("read");
                    let locked = screen.locked();
                    let found = Found {
                        locked,
                        unattended: false,
                    };
                    (found, if locked { "locked" } else { "unlocked" }, "wts")
                },
            )
            .await
        }
    }

    fn somebody() -> Controller {
        Controller {
            org: None,
            user: ObjectId::new(),
        }
    }

    /// A keeper whose last session, `who`'s, was just dropped with a lock
    /// owed, and whose lock call is `lock`.
    fn dropped(
        who: &Controller,
        lock: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Arc<Keeper> {
        let lock = Arc::new(move |_: Option<&str>| lock().map(|()| Fell::Locked));
        let keeper = Keeper::new(Duration::from_secs(600), Arc::new(|| None), lock);
        let s = ObjectId::new();
        let began = Began {
            who: Some(who.clone()),
            policy: LockOnEnd::Always,
            found: HERE,
            in_grace: false,
        };
        keeper.started(s, began);
        keeper.connected(s);
        keeper.ended(s, End::Dropped(Instant::now()));
        keeper
    }

    /// #4853 — a session of ANOTHER controller begins while the lock waits:
    /// the lock falls first, the start waits until the console reads locked
    /// (the call returns before the screen is locked, as `LockWorkStation`'s
    /// does), and only then reads what `auto` needs. So its own end locks
    /// again. The first controller's wait is over.
    #[tokio::test]
    async fn another_controllers_start_reads_the_screen_after_the_lock_fell() {
        let screen = Screen::default();
        let first = somebody();
        let keeper = dropped(&first, {
            let screen = screen.clone();
            move || {
                screen.did("lock");
                let screen = screen.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    screen.lock();
                });
                Ok(())
            }
        });
        let start = screen
            .start(&keeper, Duration::from_secs(10), &somebody())
            .await;
        assert_eq!(screen.order(), ["lock", "read"]);
        assert!(start.found.locked, "read before the screen was locked");
        assert!(!start.in_grace, "its own start, not the grace's");
        assert_eq!(keeper.meets(Some(&first)), Meets::None, "the wait is over");
    }

    /// #4853 — that wait is bounded: a lock call that does not come back, and
    /// one that says it locked while the console never reads locked, hold a
    /// start for its bound and no longer; one that fails holds it for nothing.
    /// Each start is read all the same, as the screen is then.
    #[tokio::test]
    async fn a_lock_that_does_not_fall_holds_the_next_start_for_its_bound_only() {
        use crate::lock_state::stand_in::{Stuck, WITHIN};
        const BOUND: Duration = Duration::from_millis(300);
        let (stuck, let_go) = Stuck::new();
        let took = |screen: Screen, keeper: Arc<Keeper>| async move {
            let began = Instant::now();
            let start = tokio::time::timeout(WITHIN, screen.start(&keeper, BOUND, &somebody()))
                .await
                .expect("the start came back within its bound");
            assert_eq!(screen.order(), ["lock", "read"]);
            assert!(!start.found.locked);
            began.elapsed()
        };
        let screen = Screen::default();
        let keeper = dropped(&somebody(), {
            let screen = screen.clone();
            move || {
                screen.did("lock");
                stuck.wait();
                Ok(())
            }
        });
        assert!(took(screen, keeper).await >= BOUND, "the call hung");
        drop(let_go);
        let screen = Screen::default();
        let keeper = dropped(&somebody(), {
            let screen = screen.clone();
            move || {
                screen.did("lock");
                Ok(())
            }
        });
        assert!(took(screen, keeper).await >= BOUND, "never read locked");
        let screen = Screen::default();
        let keeper = dropped(&somebody(), {
            let screen = screen.clone();
            move || {
                screen.did("lock");
                Err("no session to lock".into())
            }
        });
        assert!(took(screen, keeper).await < BOUND, "the call failed");
    }

    /// #4853 — the same controller's next start locks nothing and knows the
    /// grace ran; with no grace running a start is as before.
    #[tokio::test]
    async fn the_same_controllers_start_in_the_grace_locks_nothing() {
        let screen = Screen::default();
        let who = somebody();
        let lock = {
            let screen = screen.clone();
            move || {
                screen.did("lock");
                Ok(())
            }
        };
        let keeper = dropped(&who, lock.clone());
        let start = screen.start(&keeper, Duration::from_secs(10), &who).await;
        assert_eq!(screen.order(), ["read"]);
        assert!(start.in_grace, "the grace ran while it was read");
        let keeper = Keeper::new(
            Duration::from_secs(600),
            Arc::new(|| None),
            Arc::new(move |_| lock().map(|()| Fell::Locked)),
        );
        let start = screen.start(&keeper, Duration::from_secs(10), &who).await;
        assert_eq!(screen.order(), ["read", "read"]);
        assert!(!start.in_grace);
    }

    /// #4853 — a lock another controller's start called for that did not fall
    /// is still owed: the call failed, or the console never read locked inside
    /// the bound. That start reads the screen the first controller left open,
    /// so its own end locks, though `auto` alone found nothing to restore. So
    /// it is where the call is still on its way.
    #[tokio::test]
    async fn a_lock_that_did_not_fall_for_the_next_start_falls_at_its_end() {
        use crate::lock_state::stand_in::Stuck;
        const BOUND: Duration = Duration::from_millis(200);
        type Call = Box<dyn Fn() -> Result<(), String> + Send + Sync>;
        let (stuck, let_go) = Stuck::new();
        let calls: [(&str, Call); 3] = [
            ("failed", Box::new(|| Err("no session to lock".into()))),
            ("never read locked", Box::new(|| Ok(()))),
            (
                "still on its way",
                Box::new(move || {
                    stuck.wait();
                    Ok(())
                }),
            ),
        ];
        let mut lost = Vec::new();
        for (name, call) in calls {
            let screen = Screen::default();
            let keeper = dropped(&somebody(), {
                let screen = screen.clone();
                move || {
                    screen.did("lock");
                    call()
                }
            });
            let who = somebody();
            let start = screen.start(&keeper, BOUND, &who).await;
            assert!(!start.found.locked, "{name}");
            let s = ObjectId::new();
            let began = Began {
                who: Some(who),
                policy: start.policy,
                found: start.found,
                in_grace: start.in_grace,
            };
            keeper.started(s, began);
            keeper.connected(s);
            keeper.ended(s, End::AtOnce);
            let until = Instant::now() + Duration::from_secs(2);
            while screen.order() != ["lock", "read", "lock"] {
                if Instant::now() > until {
                    lost.push((name, screen.order()));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        drop(let_go);
        assert!(lost.is_empty(), "no lock at that session's end: {lost:?}");
    }

    /// #4853 — Linux: the session a dropped one left is the one that is locked,
    /// by its name, whatever the screen shows by then. Where it has signed out
    /// (logind does not know it any more, or keeps it `closing` for a process
    /// that stayed) nobody else's is locked in its place. A state that cannot
    /// be read holds no lock back, and a lock that fails says for which one.
    #[test]
    fn a_session_that_was_left_is_locked_by_name_and_no_other_in_its_place() {
        type Answer = Result<&'static str, &'static str>;
        const GONE: Answer = Err("Failed to lock session: No session 'c1' known");
        const SLOW: Answer = Err("Connection timed out");
        let run = |left: Option<&str>, shown: Option<&str>, state: Answer, lock: Answer| {
            let asked = Mutex::new(Vec::new());
            let done = lock_session(
                left,
                || shown.map(str::to_owned),
                |args| {
                    asked.lock().unwrap().push(args.join(" "));
                    let answer = if args[0] == "lock-session" {
                        lock
                    } else {
                        state
                    };
                    answer.map(str::to_owned).map_err(str::to_owned)
                },
            );
            (done, asked.into_inner().unwrap())
        };
        let lock_of = |id: &str| format!("lock-session {id}");
        let stranger = Some("c9");
        for (state, lock, want) in [
            // Still there, on the screen or not, or its state not to be read.
            (Ok("online"), Ok(""), Ok(Fell::Locked)),
            (Ok("active"), Ok(""), Ok(Fell::Locked)),
            (SLOW, Ok(""), Ok(Fell::Locked)),
            // Signed out.
            (Ok("closing"), Ok(""), Ok(Fell::SignedOut)),
            (GONE, GONE, Ok(Fell::SignedOut)),
            (Ok("online"), GONE, Ok(Fell::SignedOut)),
            // The lock failed.
            (
                SLOW,
                SLOW,
                Err("loginctl lock-session c1: Connection timed out".to_owned()),
            ),
        ] {
            let (done, asked) = run(Some("c1"), stranger, state, lock);
            assert_eq!(done, want, "{state:?} {lock:?}: {asked:?}");
            assert!(asked.iter().all(|a| !a.contains("c9")), "{asked:?}");
            if want == Ok(Fell::Locked) {
                assert!(asked.contains(&lock_of("c1")), "{asked:?}");
            }
        }
        // None was read: the one the screen shows, in one call, as before.
        let (done, asked) = run(None, stranger, GONE, Ok(""));
        assert_eq!((done, asked), (Ok(Fell::Locked), vec![lock_of("c9")]));
        let (done, asked) = run(None, None, GONE, Ok(""));
        assert_eq!(done, Err("seat0 has no active session to lock".into()));
        assert!(asked.is_empty(), "{asked:?}");
    }

    /// FR-164 — `auto`'s start reads the lock off the runtime's threads: the
    /// reading asks WTS, and a slow answer must park no runtime worker
    /// thread. A stand-in probe waits at a gate only a task on this
    /// one-thread runtime opens, so a reading on the runtime's thread is
    /// never let through. Nothing is read under `never` or `always`, and a
    /// reading that panicked is nothing answered: `auto` locks (D3).
    #[tokio::test(flavor = "current_thread")]
    async fn auto_s_start_reads_the_lock_off_the_runtime_s_threads() {
        use crate::lock_state::stand_in::{Gate, WITHIN};
        for policy in [LockOnEnd::Never, LockOnEnd::Always] {
            let read = read_off_runtime(
                policy,
                WITHIN,
                move || -> (Found, &'static str, &'static str) { panic!("read under {policy:?}") },
            )
            .await;
            assert_eq!(read, NOT_READ, "{policy:?}");
        }
        let (gate, keeper) = Gate::kept_by_a_task();
        let (found, _, _) = read_off_runtime(LockOnEnd::Auto, WITHIN * 2, move || {
            let through = gate.wait();
            (
                Found {
                    locked: through,
                    unattended: false,
                },
                "locked",
                "wts",
            )
        })
        .await;
        keeper.abort();
        assert!(
            found.locked,
            "auto's reading ran on a runtime thread: no other task could run while it waited"
        );
        let (found, lock, source) = read_off_runtime(LockOnEnd::Auto, WITHIN, || {
            panic!("a stand-in probe that panics")
        })
        .await;
        assert!(
            found.locked && wants_lock(LockOnEnd::Auto, found),
            "{found:?}"
        );
        assert_eq!((lock, source), ("unknown", "none"));
    }

    /// FR-164 — the signalling loop awaits `auto`'s reading at a session's
    /// start, so that wait is bounded: a reading that does not return within
    /// its bound is nothing answered, read as locked so `auto` locks at the
    /// end, with one WARN that names the bound and the caller, and the reading
    /// is left to finish on its own.
    #[tokio::test(flavor = "current_thread")]
    async fn auto_s_start_reading_past_its_bound_is_nothing_answered() {
        use crate::lock_state::stand_in::{Stuck, WITHIN};
        const BOUND: Duration = Duration::from_millis(100);
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let (stuck, let_go) = Stuck::new();
        let reading = read_off_runtime(LockOnEnd::Auto, BOUND, move || {
            stuck.wait();
            (Found::default(), "unlocked", "wts")
        });
        let (found, lock, source) = tokio::time::timeout(WITHIN, reading)
            .await
            .expect("auto's reading came back within its bound though the probe did not");
        assert!(
            found.locked && wants_lock(LockOnEnd::Auto, found),
            "{found:?}"
        );
        assert_eq!((lock, source), ("unknown", "none"));
        let text = heard.text();
        assert_eq!(
            text.matches("did not return within its bound").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("bound_ms=100") && text.contains("caller=LockOnEnd"),
            "{text}"
        );
        drop(let_go);
    }

    /// FR-164 P2a (AC8) — `auto`'s readings at many sessions' starts leave
    /// one read in flight (Windows' path, [`read_in_flight`]): eight starts
    /// under `auto`, while WTS does not answer, enter the probe once, and
    /// each start, within its bound, is nothing answered, read as locked,
    /// each saying so as before. Nothing is read under `never` or `always`;
    /// an answer is what was found from it, and a probe that panicked is
    /// nothing answered too. A start whose kind is at its cap is nothing
    /// answered, and says no bound was missed: the cap says so.
    #[tokio::test(flavor = "current_thread")]
    async fn many_auto_reads_leave_one_read_in_flight() {
        use crate::lock_state::stand_in::{self, Stuck};
        use crate::lock_state::{Caller, Came, LockState, Warns, read_soon};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        const N: usize = 8;
        const BOUND: Duration = Duration::from_millis(200);
        const SAID: &str = "did not return within its bound";
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let slot = stand_in::fresh();
        let (stuck, let_go) = Stuck::new();
        let stuck = Arc::new(stuck);
        let entered = Arc::new(AtomicUsize::new(0));
        let read = || {
            let (stuck, entered) = (Arc::clone(&stuck), Arc::clone(&entered));
            let read = move || {
                entered.fetch_add(1, Ordering::Relaxed);
                stuck.wait();
                stand_in::wts(LockState::Unlocked)
            };
            read_soon(
                slot,
                stand_in::SHARED,
                Caller::LockOnEnd,
                BOUND,
                Warns::Caller,
                read,
            )
        };
        let nothing_found =
            |_: crate::lock_state::LockedOrSecure| -> (Found, &'static str, &'static str) {
                unreachable!("nothing answered")
            };
        for policy in [LockOnEnd::Never, LockOnEnd::Always] {
            let reading = read_in_flight(policy, BOUND, read(), nothing_found).await;
            assert_eq!(reading, NOT_READ, "{policy:?}");
        }
        assert_eq!(
            entered.load(Ordering::Relaxed),
            0,
            "read under never or always"
        );
        let mut starts = tokio::task::JoinSet::new();
        for _ in 0..N {
            let reading = read();
            starts.spawn(async move {
                let began = std::time::Instant::now();
                let found = read_in_flight(LockOnEnd::Auto, BOUND, reading, nothing_found).await;
                (found, began.elapsed())
            });
        }
        while let Some(start) = starts.join_next().await {
            let ((found, lock, source), took) = start.unwrap();
            assert!(
                found.locked && wants_lock(LockOnEnd::Auto, found),
                "{found:?}"
            );
            assert_eq!((lock, source), ("unknown", "none"));
            assert!(
                took < BOUND + Duration::from_secs(2),
                "a start waited {took:?}"
            );
        }
        // The kind's reader enters the probe, once for every start.
        tokio::time::timeout(stand_in::WITHIN, async {
            while entered.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the kind's reader enters the probe");
        assert_eq!(
            entered.load(Ordering::Relaxed),
            1,
            "one read in flight for every start"
        );
        let text = heard.text();
        assert_eq!(text.matches(SAID).count(), N, "{text}");
        assert!(
            text.contains("bound_ms=200") && text.contains("caller=LockOnEnd"),
            "{text}"
        );
        drop(let_go);
        // An answer is what was found from it; a probe that panicked is
        // nothing answered.
        let locked = stand_in::wts(LockState::Locked);
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async move { Came::Answer(locked) },
            |lock| {
                (
                    found_from(lock, None),
                    lock.state_word(),
                    lock.source_word(),
                )
            },
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("locked", "wts"));
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async { Came::Panicked },
            nothing_found,
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("unknown", "none"));
        // At the cap no read started: nothing answered, and no line that
        // says a bound was missed.
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async { Came::Capped },
            nothing_found,
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("unknown", "none"));
        let text = heard.saw(SAID);
        assert_eq!(text.matches(SAID).count(), N, "{text}");
    }
}
