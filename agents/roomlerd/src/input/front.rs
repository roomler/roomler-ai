// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3316 — the window in front, as the input arbiter has to know it.
//!
//! Windows takes no input from a program for one that has more rights: a
//! higher integrity level, as a program started as administrator has (UIPI).
//! A per-user worker has a person's own rights. While such a window is in
//! front, everything the worker injects is refused, a click on a normal window
//! beside it included, and `SendInput` answers as if it had gone in. So a key
//! that was down when the window came up stays down when it is let go.
//!
//! ⚠️ The key state is no witness meanwhile. Read on Windows 11: as Event
//! Viewer came to the front, `GetAsyncKeyState` told a normal program that no
//! key was down while Ctrl was, and it told the truth again as the normal
//! window came back. A read right after the release would say that it landed.
//! So the window's rights say that a release is in doubt, and the key is asked
//! for only once the window in front takes this worker's input
//! ([`super::held_back`]).
//!
//! ⚠️ One read of one key, one that a controller let go of here, and never in
//! a loop: polling the keyboard is what a keylogger looks like to EDR.
//!
//! Nothing stands above a SystemContext worker, and off Windows nothing
//! refuses input this way: there the arbiter has no [`Front`].

use std::sync::Arc;
use std::time::Duration;

use super::arbiter::Held;

/// What the arbiter reads of the desktop it injects into. Every read answers
/// at once: it runs on the arbiter's thread.
pub(super) trait Front: Send + Sync {
    /// Whether the system refuses this worker's input for the window in front.
    /// `None`: no window is in front, or none that can be read.
    fn refuses(&self) -> Option<bool>;

    /// Whether the system holds `held` down, the key or button as this worker
    /// sends it. True only while [`Self::refuses`] is `Some(false)`.
    fn down(&self, held: Held) -> bool;

    /// How long ago a person last touched the machine's own keyboard or mouse,
    /// which the controllers' input is not. `None`: not known.
    fn person_idle(&self) -> Option<Duration>;
}

/// The [`Front`] of the desktop this process injects into, where a window may
/// refuse its input.
///
/// `ROOMLERD_INPUT_RELEASE_AGAIN=0` gives none, read as the arbiter starts: a
/// release that was refused is then lost, as before.
pub(super) fn of_this_worker() -> Option<Arc<dyn Front>> {
    #[cfg(all(target_os = "windows", feature = "enigo-input"))]
    {
        let own = crate::win_token::own_integrity_rid().filter(|own| may_be_refused(*own))?;
        if !tunnel_core::env::flag("INPUT_RELEASE_AGAIN", true) {
            tracing::info!(
                "input arbiter: a release that a window with more rights refuses is not repeated \
                 (ROOMLERD_INPUT_RELEASE_AGAIN, #3316)"
            );
            return None;
        }
        Some(Arc::new(win::Desktop::of(own)))
    }
    #[cfg(not(all(target_os = "windows", feature = "enigo-input")))]
    {
        None
    }
}

/// `SECURITY_MANDATORY_SYSTEM_RID`: the level of a SystemContext worker.
#[cfg(any(test, all(target_os = "windows", feature = "enigo-input")))]
const SYSTEM: u32 = 0x4000;

/// Whether a window can stand above a worker of this integrity level.
#[cfg(any(test, all(target_os = "windows", feature = "enigo-input")))]
fn may_be_refused(own: u32) -> bool {
    own < SYSTEM
}

/// The rights of the program a window belongs to, as this worker can read
/// them.
#[cfg(any(test, all(target_os = "windows", feature = "enigo-input")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rights {
    /// Its integrity level.
    Level(u32),
    /// The system does not let this worker ask, which is how it treats a
    /// program with more rights.
    Closed,
}

/// Whether the system refuses a worker of level `own` the input to a program
/// of `theirs`. A [`Rights::Closed`] one may be another person's with no more
/// rights: that costs a read of what was let go there, and no input.
#[cfg(any(test, all(target_os = "windows", feature = "enigo-input")))]
fn stands_above(own: u32, theirs: Rights) -> bool {
    match theirs {
        Rights::Level(level) => level > own,
        Rights::Closed => true,
    }
}

#[cfg(all(target_os = "windows", feature = "enigo-input"))]
mod win {
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse as vk;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::{Front, Held, Rights, stands_above};
    use crate::input::Button;
    use crate::win_token::{Owned, integrity_rid};

    pub(super) struct Desktop {
        /// This process's integrity level.
        own: u32,
        /// The last window asked about, its process, and the answer: a
        /// process's level never changes, and one window stays in front for
        /// many key-ups.
        last: Mutex<Option<(isize, u32, bool)>>,
    }

    impl Desktop {
        pub(super) fn of(own: u32) -> Self {
            Self {
                own,
                last: Mutex::new(None),
            }
        }
    }

    impl Front for Desktop {
        fn refuses(&self) -> Option<bool> {
            // SAFETY: no arguments; null while no window is in front.
            let window = unsafe { GetForegroundWindow() };
            let mut pid = 0;
            // SAFETY: a window handle, stale or null at worst, and a valid
            // out-param, which stays 0 for such a one.
            unsafe { GetWindowThreadProcessId(window, &mut pid) };
            if pid == 0 {
                return None;
            }
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((of, process, refuses)) = *last
                && (of, process) == (window as isize, pid)
            {
                return Some(refuses);
            }
            let refuses = stands_above(self.own, rights_of(pid)?);
            *last = Some((window as isize, pid, refuses));
            Some(refuses)
        }

        fn down(&self, held: Held) -> bool {
            sent_as(held).is_some_and(|key| {
                // SAFETY: a plain state query; the high bit is "down now".
                (unsafe { vk::GetAsyncKeyState(key.into()) }) as u16 & 0x8000 != 0
            })
        }

        fn person_idle(&self) -> Option<Duration> {
            crate::presence::person_idle()
        }
    }

    /// `None` when the process is gone.
    pub(super) fn rights_of(pid: u32) -> Option<Rights> {
        // SAFETY: plain values; null when it is refused.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let Some(process) = Owned::new(process) else {
            return closed();
        };
        let mut token = std::ptr::null_mut();
        // SAFETY: a live process handle and a valid out-param.
        if unsafe { OpenProcessToken(process.raw(), TOKEN_QUERY, &mut token) } == 0 {
            return closed();
        }
        integrity_rid(Owned::new(token)?.raw()).map(Rights::Level)
    }

    /// What the call that just failed says of the program.
    fn closed() -> Option<Rights> {
        // SAFETY: a thread-local read.
        (unsafe { GetLastError() } == ERROR_ACCESS_DENIED).then_some(Rights::Closed)
    }

    /// The virtual key or button that `enigo_backend` sends for `held`: one
    /// for both Enters, and one for both sides of a modifier. ⚠️ Windows files
    /// that modifier as the LEFT one and answers for either side, so a person's
    /// right-hand one reads down too. The release is again the left one's: it
    /// does not let go of theirs. `None` for a key whose virtual key hangs on
    /// the layout (punctuation): left down, it changes no other key.
    pub(super) fn sent_as(held: Held) -> Option<u16> {
        // A code within a run of keys that both tables have in one order.
        let run = |first: u16, code: u32, from: u32| first + (code - from) as u16;
        let code = match held {
            Held::Btn(button) => {
                return Some(match button {
                    Button::Left => vk::VK_LBUTTON,
                    Button::Right => vk::VK_RBUTTON,
                    Button::Middle => vk::VK_MBUTTON,
                    Button::Back => vk::VK_XBUTTON1,
                    Button::Forward => vk::VK_XBUTTON2,
                });
            }
            Held::Key(code) => code,
        };
        Some(match code {
            0x04..=0x1d => run(vk::VK_A, code, 0x04),
            0x1e..=0x26 => run(vk::VK_1, code, 0x1e),
            0x27 => vk::VK_0,
            0x28 | 0x58 => vk::VK_RETURN,
            0x29 => vk::VK_ESCAPE,
            0x2a => vk::VK_BACK,
            0x2b => vk::VK_TAB,
            0x2c => vk::VK_SPACE,
            0x39 => vk::VK_CAPITAL,
            0x3a..=0x45 => run(vk::VK_F1, code, 0x3a),
            0x46 => vk::VK_SNAPSHOT,
            0x47 => vk::VK_SCROLL,
            0x48 => vk::VK_PAUSE,
            0x49 => vk::VK_INSERT,
            0x4a => vk::VK_HOME,
            0x4b => vk::VK_PRIOR,
            0x4c => vk::VK_DELETE,
            0x4d => vk::VK_END,
            0x4e => vk::VK_NEXT,
            0x4f => vk::VK_RIGHT,
            0x50 => vk::VK_LEFT,
            0x51 => vk::VK_DOWN,
            0x52 => vk::VK_UP,
            0x53 => vk::VK_NUMLOCK,
            0x54 => vk::VK_DIVIDE,
            0x55 => vk::VK_MULTIPLY,
            0x56 => vk::VK_SUBTRACT,
            0x57 => vk::VK_ADD,
            0x59..=0x61 => run(vk::VK_NUMPAD1, code, 0x59),
            0x62 => vk::VK_NUMPAD0,
            0x63 => vk::VK_DECIMAL,
            0x65 => vk::VK_APPS,
            0xe0 | 0xe4 => vk::VK_CONTROL,
            0xe1 | 0xe5 => vk::VK_SHIFT,
            0xe2 | 0xe6 => vk::VK_MENU,
            0xe3 | 0xe7 => vk::VK_LWIN,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEDIUM: u32 = 0x2000;
    const HIGH: u32 = 0x3000;

    /// A per-user worker (medium) is refused by a program started as
    /// administrator (high) and by one that it may not even ask about, and by
    /// no other. A worker that was itself started as administrator is refused
    /// by neither kind it can read.
    #[test]
    fn a_window_refuses_a_worker_with_fewer_rights_than_its_program() {
        for (own, theirs, refused) in [
            (MEDIUM, Rights::Level(0x1000), false),
            (MEDIUM, Rights::Level(MEDIUM), false),
            (MEDIUM, Rights::Level(HIGH), true),
            (MEDIUM, Rights::Level(SYSTEM), true),
            (MEDIUM, Rights::Closed, true),
            (HIGH, Rights::Level(MEDIUM), false),
            (HIGH, Rights::Level(HIGH), false),
        ] {
            assert_eq!(stands_above(own, theirs), refused, "{own:#x} {theirs:?}");
        }
    }

    /// Nothing stands above a SystemContext worker, so its arbiter looks at no
    /// window and repeats no release: its input is as it was.
    #[test]
    fn a_system_worker_looks_at_no_window() {
        assert!(!may_be_refused(SYSTEM));
        assert!(may_be_refused(MEDIUM) && may_be_refused(HIGH));
    }

    /// Every key the injector sends as a virtual key of its own can be asked
    /// for again. The rest is punctuation, sent by the layout in front.
    #[cfg(all(target_os = "windows", feature = "enigo-input"))]
    #[test]
    fn every_key_the_injector_sends_can_be_asked_for() {
        use crate::input::enigo_backend::hid_to_key;
        let punctuation = |key: enigo::Key| matches!(key, enigo::Key::Unicode(_));
        for code in 0..=0xff {
            let sent = hid_to_key(code).filter(|key| !punctuation(*key));
            let asked = win::sent_as(Held::Key(code));
            assert_eq!(asked.is_some(), sent.is_some(), "{code:#x}: {sent:?}");
            if let Some(enigo::Key::Other(key)) = sent {
                assert_eq!(asked.map(u32::from), Some(key), "{code:#x}");
            }
        }
    }

    /// The read itself, on processes whose answer is known: this one's own
    /// level, and nothing for one that is not there (0 is no process a program
    /// can open).
    #[cfg(all(target_os = "windows", feature = "enigo-input"))]
    #[test]
    fn a_programs_rights_are_read_from_its_process() {
        let own = crate::win_token::own_integrity_rid().expect("this process's level");
        assert_eq!(win::rights_of(std::process::id()), Some(Rights::Level(own)));
        assert_eq!(win::rights_of(0), None);
    }
}
