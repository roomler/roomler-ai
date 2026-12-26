// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What this host tells of an X display without connecting to it (FR-93 P2b,
//! #2029).
//!
//! On a Wayland desktop the X server is Xwayland, and GNOME starts it on
//! demand, for the first client that connects. So a read that connects can
//! itself be what starts one, and a connection somebody holds is what keeps
//! it. Two readers ask here first whether one runs already: the desktop
//! brief's prediction (`input::reach::predicted`), and the X11 consent panel
//! at each question (`indicator::x11`).

/// Whether the session an environment describes is a Wayland one, from its
/// `XDG_SESSION_TYPE` and `WAYLAND_DISPLAY`. A session that says X11 is X11,
/// whatever else is in the environment (a nested compositor's socket, say).
/// Unset, or `tty` / `unspecified` from a start outside the session manager:
/// a Wayland compositor's socket decides.
pub(crate) fn wayland_session(session_type: Option<&str>, wayland_display: Option<&str>) -> bool {
    match session_type
        .map(|t| t.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("wayland") => true,
        Some("x11") => false,
        _ => wayland_display.is_some_and(|w| !w.trim().is_empty()),
    }
}

/// `":0"` / `":0.0"` / `"unix:1"` → the display number. `None` for anything
/// else (a TCP display is never Xwayland's).
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(feature = "enigo-input", feature = "viewer-indicator-x11")
    )),
    allow(dead_code)
)]
pub(crate) fn display_number(display: &str) -> Option<&str> {
    let (host, rest) = display.rsplit_once(':')?;
    if !(host.is_empty() || host == "unix") {
        return None;
    }
    let number = rest.split('.').next()?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(number)
}

/// Does a NUL-separated command line serve display `:number`?
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(feature = "enigo-input", feature = "viewer-indicator-x11")
    )),
    allow(dead_code)
)]
pub(crate) fn cmdline_serves(cmdline: &[u8], number: &str) -> bool {
    let want = format!(":{number}");
    cmdline.split(|b| *b == 0).any(|a| a == want.as_bytes())
}

/// Is an Xwayland process serving display `:number`? Read from `/proc` (its
/// `comm` and command line, which a sandboxed daemon may read), never by
/// connecting. A `/proc` that cannot be read counts as none running.
#[cfg(all(
    target_os = "linux",
    any(feature = "enigo-input", feature = "viewer-indicator-x11")
))]
pub(crate) fn xwayland_serves(number: &str) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|p| {
        let path = p.path();
        std::fs::read_to_string(path.join("comm")).is_ok_and(|c| c.trim() == "Xwayland")
            && std::fs::read(path.join("cmdline")).is_ok_and(|c| cmdline_serves(&c, number))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_numbers_are_parsed_and_tcp_displays_refused() {
        assert_eq!(display_number(":0"), Some("0"));
        assert_eq!(display_number(":12.0"), Some("12"));
        assert_eq!(display_number("unix:1"), Some("1"));
        assert_eq!(display_number("10.0.0.1:0"), None);
        assert_eq!(display_number(":x"), None);
        assert_eq!(display_number(""), None);
    }

    /// The session's own word first, then a compositor's socket.
    #[test]
    fn a_session_is_wayland_by_its_type_and_else_by_a_compositors_socket() {
        for (session_type, wayland_display, wayland) in [
            (Some("wayland"), Some("wayland-0"), true),
            (Some("wayland"), None, true),
            (Some(" Wayland "), None, true),
            (Some("x11"), None, false),
            (Some("x11"), Some("wayland-1"), false),
            (Some("tty"), Some("wayland-0"), true),
            (Some("tty"), None, false),
            (Some(""), Some(""), false),
            (None, Some("wayland-0"), true),
            (None, None, false),
        ] {
            assert_eq!(
                wayland_session(session_type, wayland_display),
                wayland,
                "{session_type:?} {wayland_display:?}"
            );
        }
    }
}
