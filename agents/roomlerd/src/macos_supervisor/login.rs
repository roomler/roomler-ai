// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3750 — which login a worker serves, as distinct from whose.
//!
//! Two logins of one person share a uid. A log-out and a login that both fall
//! between two polls therefore changed nothing the supervisor read, and the
//! worker of the ended login stayed: attached, and outside every login
//! session, so each remote-desktop session was refused with `no_display`
//! until the daemon restarted. Two looks close it, one on each side:
//!
//! | who | looks at | and then |
//! |---|---|---|
//! | the supervisor, at each poll | the audit session of the login at the console ([`console_login`]) | another login replaces the worker ([`super::decide`]) |
//! | the worker, every [`OWN_SESSION_LOOK`] | whether it is still in a login session (`tcc::has_gui_session`) | it leaves with [`SESSION_ENDED_EXIT_CODE`], and the next one starts with no backoff ([`super::respawn_after`]) |
//!
//! **Why the audit session.** It is the number the kernel itself goes by to
//! tell whether a process belongs to the login at the console: `IOUserClient`'s
//! `consolesession` privilege compares a process's audit session with
//! `kCGSSessionAuditIDKey` of the console's entry in `IOConsoleUsers`, on the
//! root of the I/O registry (xnu, `clientHasPrivilege`). `launchctl asuser`
//! puts the worker into the audit session of the login it joins. And a root
//! daemon can read the registry, where the window server refuses it.
//!
//! The decisions are pure and run on every platform. The registry read is
//! macOS's own.
//!
//! [`SESSION_ENDED_EXIT_CODE`]: crate::watchdog::SESSION_ENDED_EXIT_CODE

use std::time::Duration;

/// How often a worker looks at its own login session: one question to the
/// window server.
pub const OWN_SESSION_LOOK: Duration = Duration::from_secs(2);

/// How many looks in a row must find no login session before the worker
/// leaves, so that one failed answer never ends a healthy worker.
pub const GONE_LOOKS: u32 = 2;

/// One entry of the window server's session list, as far as it is read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleSession {
    /// It is the session on the screen.
    pub on_console: bool,
    /// Whose it is.
    pub uid: u32,
    /// Its audit session.
    pub login: u32,
}

/// The login `uid` has at the console, or `None` when the list names none:
/// the login is not complete yet, or the list could not be read.
pub fn login_of(sessions: &[ConsoleSession], uid: u32) -> Option<u32> {
    sessions
        .iter()
        .find(|s| s.on_console && s.uid == uid)
        .map(|s| s.login)
}

/// Whether the worker started for `worker` still serves the login at the
/// console. A console login that cannot be read is no reason to stop a worker.
/// A worker started while it could not be read may have joined the login that
/// was ending, so the first login read after it counts as another one.
pub fn same_login(worker: Option<u32>, console: Option<u32>) -> bool {
    console.is_none() || worker == console
}

/// What a worker knows of its own login session.
#[derive(Debug, Default)]
pub struct OwnSession {
    /// A look has found the session. A worker that never was in one has
    /// nothing to lose, and leaves the case to the supervisor.
    seen: bool,
    /// The looks in a row that found none.
    gone: u32,
}

impl OwnSession {
    /// One look's answer, and whether the session has ended.
    pub fn ended(&mut self, in_session: bool) -> bool {
        if in_session {
            self.seen = true;
            self.gone = 0;
        } else if self.seen {
            self.gone += 1;
        }
        self.gone >= GONE_LOOKS
    }
}

/// Return once this process's login session has ended: `look` says whether it
/// is in one, and `wait` passes the time between two looks.
pub fn wait_for_the_end(mut look: impl FnMut() -> bool, mut wait: impl FnMut(Duration)) {
    let mut own = OwnSession::default();
    while !own.ended(look()) {
        wait(OWN_SESSION_LOOK);
    }
}

/// The worker's look, on a thread of its own: the window server's answer can
/// be slow, and no runtime worker waits for it. `leave` runs once, when the
/// login session this worker was started in has ended.
#[cfg(target_os = "macos")]
pub fn leave_with_the_session(leave: impl FnOnce() + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("roomlerd-login".into())
        .spawn(move || {
            wait_for_the_end(crate::tcc::has_gui_session, std::thread::sleep);
            tracing::warn!(
                "this worker's login session has ended; leaving, so the daemon starts another \
                 one in the next login (#3750)"
            );
            leave();
        });
    if let Err(e) = spawned {
        // The supervisor's own look at the console still replaces this worker.
        tracing::warn!(error = %e, "could not start the look at this worker's login session");
    }
}

/// The login `uid` has at the console now ([`login_of`]).
#[cfg(target_os = "macos")]
pub fn console_login(uid: u32) -> Option<u32> {
    login_of(&registry::console_sessions(), uid)
}

/// The window server's session list, from the root of the I/O registry.
#[cfg(target_os = "macos")]
mod registry {
    use super::ConsoleSession;
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;

    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    /// `kCFNumberSInt64Type`.
    const CF_NUMBER_SINT64: isize = 4;
    /// `kIOMainPortDefault`.
    const IO_MAIN_PORT_DEFAULT: u32 = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        /// The root entry; 0 when there is none.
        fn IORegistryGetRootEntry(main_port: u32) -> u32;
        fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: CFTypeRef,
            allocator: *const c_void,
            options: u32,
        ) -> CFTypeRef;
        fn IOObjectRelease(object: u32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFRelease(cf: CFTypeRef);
        fn CFArrayGetTypeID() -> usize;
        fn CFArrayGetCount(array: CFTypeRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFDictionaryGetValue(dict: CFTypeRef, key: *const c_void) -> *const c_void;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: CFTypeRef) -> bool;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value: *mut c_void) -> bool;
    }

    /// A CoreFoundation object this module owns; it may be NULL.
    struct Owned(CFTypeRef);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a Create result, owned here and released once.
                unsafe { CFRelease(self.0) }
            }
        }
    }

    fn cfstr(s: &str) -> Owned {
        // SAFETY: the bytes outlive the call, and CoreFoundation copies them.
        Owned(unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                CF_STRING_ENCODING_UTF8,
                0,
            )
        })
    }

    /// `dict[key]` as a number; a boolean reads as 0 or 1.
    fn number(dict: CFTypeRef, key: &str) -> Option<i64> {
        let key = cfstr(key);
        if key.0.is_null() {
            return None;
        }
        // SAFETY: `dict` is a live dictionary, and the value is borrowed from
        // it. Each getter runs on an object of its own type only.
        unsafe {
            let value = CFDictionaryGetValue(dict, key.0);
            if value.is_null() {
                return None;
            }
            let kind = CFGetTypeID(value);
            if kind == CFBooleanGetTypeID() {
                return Some(i64::from(CFBooleanGetValue(value)));
            }
            let mut n: i64 = 0;
            (kind == CFNumberGetTypeID()
                && CFNumberGetValue(value, CF_NUMBER_SINT64, (&raw mut n).cast()))
            .then_some(n)
        }
    }

    /// Empty when the list cannot be read. An entry with no audit session or
    /// no owner is left out.
    pub(super) fn console_sessions() -> Vec<ConsoleSession> {
        let key = cfstr("IOConsoleUsers");
        if key.0.is_null() {
            return Vec::new();
        }
        // SAFETY: a plain lookup; 0 when there is no root entry.
        let root = unsafe { IORegistryGetRootEntry(IO_MAIN_PORT_DEFAULT) };
        if root == 0 {
            return Vec::new();
        }
        // SAFETY: a live entry and key. The property is a Create result, so
        // ours; the entry is released once, after its one use.
        let list = Owned(unsafe {
            let list = IORegistryEntryCreateCFProperty(root, key.0, std::ptr::null(), 0);
            IOObjectRelease(root);
            list
        });
        // SAFETY: the type is asked before the array is read as one.
        if list.0.is_null() || unsafe { CFGetTypeID(list.0) != CFArrayGetTypeID() } {
            return Vec::new();
        }
        // SAFETY: an array this function owns until it returns.
        let count = unsafe { CFArrayGetCount(list.0) };
        (0..count)
            .filter_map(|i| {
                // SAFETY: `i` is inside the array; the entry is borrowed, and
                // read as a dictionary only when it is one.
                let entry = unsafe { CFArrayGetValueAtIndex(list.0, i) };
                if entry.is_null() || unsafe { CFGetTypeID(entry) != CFDictionaryGetTypeID() } {
                    return None;
                }
                Some(ConsoleSession {
                    on_console: number(entry, "kCGSSessionOnConsoleKey") == Some(1),
                    uid: u32::try_from(number(entry, "kCGSSessionUserIDKey")?).ok()?,
                    login: u32::try_from(number(entry, "kCGSSessionAuditIDKey")?).ok()?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(on_console: bool, uid: u32, login: u32) -> ConsoleSession {
        ConsoleSession {
            on_console,
            uid,
            login,
        }
    }

    /// The login read is the console's and this person's: a session switched
    /// away, another person's and the login window's are none of it.
    #[test]
    fn the_login_is_the_persons_own_at_the_console() {
        let switched = [at(false, 501, 100_010), at(true, 502, 100_020)];
        assert_eq!(login_of(&switched, 502), Some(100_020));
        assert_eq!(login_of(&switched, 501), None, "switched away");
        let login_window = [at(true, 0, 100_030)];
        assert_eq!(login_of(&login_window, 501), None);
        assert_eq!(login_of(&[], 501), None);
    }

    /// A worker leaves when its session has gone, and not before: one failed
    /// look is no end, and a worker that never was in a session stays.
    #[test]
    fn a_session_ends_after_two_looks_in_a_row_without_it() {
        let ended_at = |looks: &[bool]| {
            let mut own = OwnSession::default();
            looks.iter().position(|&l| own.ended(l))
        };
        assert_eq!(ended_at(&[true, false, false]), Some(2));
        assert_eq!(ended_at(&[true, false, true, false, false]), Some(4));
        assert_eq!(ended_at(&[true, false, true, false, true]), None);
        assert_eq!(ended_at(&[false; 10]), None, "never in a session");
        assert_eq!(ended_at(&[false, true, false, false]), Some(3));
    }

    /// #3750 — the worker whose session ends takes the graceful door, with the
    /// code that tells the supervisor why.
    #[test]
    fn a_worker_whose_session_ended_leaves_with_the_code() {
        use crate::watchdog::SESSION_ENDED_EXIT_CODE;
        let dir = tempfile::tempdir().unwrap();
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let door = crate::localapi_state::RestartHandle::new(
            crate::supervision::Supervision::MacosSupervisor,
            stop,
            std::time::Instant::now(),
            dir.path().join("restart.json"),
        );
        let mut looks = [true, true, false, false].into_iter();
        let mut waited = Duration::ZERO;
        wait_for_the_end(
            || {
                assert_eq!(door.accepted_exit_code(), None, "left too early");
                looks.next().expect("looked on after the end")
            },
            |d| waited += d,
        );
        door.leave_with(SESSION_ENDED_EXIT_CODE);
        assert_eq!(waited, OWN_SESSION_LOOK * 3);
        assert_eq!(door.accepted_exit_code(), Some(SESSION_ENDED_EXIT_CODE));
        assert!(*stopping.borrow(), "the graceful stop has begun");
    }

    /// The registry on a real Mac: whoever `/dev/console` belongs to has a
    /// login there, and it reads the same twice.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_console_login_reads_on_a_real_mac() {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/dev/console").unwrap().uid();
        if uid == 0 {
            eprintln!("nobody is signed in at this Mac's screen: no login to read");
            return;
        }
        let list = registry::console_sessions();
        let login = console_login(uid);
        assert!(login.is_some_and(|l| l > 0), "uid {uid} in {list:?}");
        assert_eq!(login, console_login(uid));
    }
}
