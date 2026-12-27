// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What this host tells of an X display without connecting to it (FR-93 P2b,
//! #2029).
//!
//! On a Wayland desktop the X server is Xwayland, and GNOME starts it on
//! demand, for the first client that connects. So a read that connects can
//! itself be what starts one, and a connection somebody holds is what keeps
//! it. GNOME's own programs connect with it too and hold it until the person
//! signs out, so one read that lets go at once is enough.
//!
//! Five readers ask here first: the hello's look at the screens
//! (`displays::enumerate`) and the desktop brief's prediction
//! (`input::reach::predicted`) through [`connect_starts_none`], keep busy's X11
//! host and the presence sampler through [`is_xwayland`], and the X11 consent
//! panel at each question (`indicator::x11`).

/// Whether a connect to this process's own X display (`DISPLAY`) starts no X
/// server (#2029). For a read that can go without its answer. `kind` is
/// logind's type for the session a controller would see
/// (`desktop_brief::kind_now`), asked for only when it decides.
///
/// - An X server that `/proc` shows for this display runs already: an Xwayland,
///   Xorg, or the virtual desktop's Xvfb, whatever session is beside it.
/// - None is seen: on a Wayland desktop ([`on_wayland`]) the compositor would
///   start one, so no. Anywhere else the server is a real one that `/proc` does
///   not name (a display manager's Xorg, one outside this container), so yes.
/// - No `DISPLAY`: there is nothing to connect to, and so nothing to start.
/// - The daemon's own virtual desktop: no compositor starts a server for that
///   display, also while its Xvfb is down.
#[cfg(all(
    target_os = "linux",
    any(feature = "enigo-input", feature = "scrap-capture")
))]
pub(crate) fn connect_starts_none(kind: impl FnOnce() -> String) -> bool {
    let var = |name| std::env::var(name).ok();
    let Some(display) = var("DISPLAY") else {
        return true;
    };
    if crate::virtual_desktop::active() {
        return true;
    }
    let runs = |number: &str| serves(number, |program| program.starts_with('X'));
    display_number(&display).is_some_and(runs)
        || !on_wayland(
            &kind(),
            var("XDG_SESSION_TYPE").as_deref(),
            var("WAYLAND_DISPLAY").as_deref(),
            compositor_listens,
        )
}

/// Whether this process's own X display is an Xwayland, or a connect to it would
/// start one (#2029). For a reader that an Xwayland is no use to (keep busy, the
/// presence sampler), so that it need not connect to learn that. `kind` as in
/// [`connect_starts_none`].
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
pub(crate) fn is_xwayland(kind: impl FnOnce() -> String) -> bool {
    let display = std::env::var("DISPLAY").unwrap_or_default();
    display_number(&display).is_some_and(xwayland_serves) || !connect_starts_none(kind)
}

/// Whether the desktop behind this process's display is a Wayland one: by
/// logind's word (`kind`), which is the newest. Without one (`none`: the
/// session is in the background, or logind does not answer) by the
/// environment's. Where that says nothing either (a unit that was given
/// `DISPLAY` alone) by a compositor that listens in the person's runtime
/// folder. Without any of them it is none: a container or a virtual desktop has
/// a real X server there, and must keep it.
#[cfg(all(
    target_os = "linux",
    any(feature = "enigo-input", feature = "scrap-capture")
))]
fn on_wayland(
    kind: &str,
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    compositor_listens: impl FnOnce() -> bool,
) -> bool {
    let says = match kind {
        "wayland" | "x11" => Some(kind),
        _ => session_type,
    };
    let x11 = says.is_some_and(|t| t.trim().eq_ignore_ascii_case("x11"));
    wayland_session(says, wayland_display) || (!x11 && compositor_listens())
}

/// Whether a Wayland compositor listens in this account's runtime folder
/// (`$XDG_RUNTIME_DIR/wayland-0`), read from the kernel's list of sockets: a
/// file that a compositor left behind is not in it. Root has no such folder
/// (`appdirs::own_folders`), so for a root daemon this says nothing.
#[cfg(all(
    target_os = "linux",
    any(feature = "enigo-input", feature = "scrap-capture")
))]
fn compositor_listens() -> bool {
    let Some(dir) = roomler_node_core::appdirs::own_folders().and_then(|own| own.runtime) else {
        return false;
    };
    let socket = format!(" {}", dir.join("wayland-").display());
    std::fs::read_to_string("/proc/net/unix").is_ok_and(|all| all.contains(&socket))
}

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
        any(
            feature = "enigo-input",
            feature = "scrap-capture",
            feature = "viewer-indicator-x11"
        )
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
        any(
            feature = "enigo-input",
            feature = "scrap-capture",
            feature = "viewer-indicator-x11"
        )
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
    serves(number, |program| program == "Xwayland")
}

/// [`xwayland_serves`], for whichever X server `is_server` takes by its
/// program's name.
#[cfg(all(
    target_os = "linux",
    any(
        feature = "enigo-input",
        feature = "scrap-capture",
        feature = "viewer-indicator-x11"
    )
))]
fn serves(number: &str, is_server: impl Fn(&str) -> bool) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|p| {
        let path = p.path();
        std::fs::read_to_string(path.join("comm")).is_ok_and(|c| is_server(c.trim()))
            && std::fs::read(path.join("cmdline")).is_ok_and(|c| cmdline_serves(&c, number))
    })
}

/// #2029 — which sessions a read of the X display may connect in, as one table
/// for every reader: a display of the test's own that counts its connections,
/// and a process of its own that reads, in the environment of the session.
#[cfg(all(
    test,
    target_os = "linux",
    any(feature = "enigo-input", feature = "scrap-capture")
))]
pub(crate) mod stand_in {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::{SocketAddr, UnixListener};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    /// Set in the process that reads.
    const CHILD: &str = "ROOMLERD_TEST_X_CHILD";
    /// What it says once it has read.
    const READ: &str = "the display was read";

    /// One session, as a daemon finds it.
    pub(crate) struct Session {
        pub(crate) what: &'static str,
        /// `XDG_SESSION_TYPE` and `WAYLAND_DISPLAY` of the daemon.
        pub(crate) env: &'static [(&'static str, &'static str)],
        /// `Active` and `Type` of this account's session. `None`: logind does
        /// not answer.
        logind: Option<(&'static str, &'static str)>,
        /// A compositor listens in the account's runtime folder.
        compositor: bool,
        /// The X server that runs, and what its display's number has behind the
        /// daemon's: nothing, or a digit, for another that begins like it.
        runs: Option<(&'static str, &'static str)>,
        /// How many connections one read makes.
        connects: usize,
    }

    impl Session {
        /// The person's desktop is a Wayland one: a connect starts no X server
        /// only where an Xwayland runs.
        pub(crate) fn wayland(&self) -> bool {
            self.connects == 0 || self.runs == Some(("Xwayland", ""))
        }
    }

    const SILENT: &[(&str, &str)] = &[];
    const WAYLAND: &[(&str, &str)] = &[
        ("XDG_SESSION_TYPE", "wayland"),
        ("WAYLAND_DISPLAY", "wayland-0"),
    ];
    const X11: &[(&str, &str)] = &[("XDG_SESSION_TYPE", "x11")];
    const ON_WAYLAND: Option<(&str, &str)> = Some(("yes", "wayland"));

    /// The upper half is Wayland, where a connect starts an Xwayland unless one
    /// runs. In the lower half the display has a real X server.
    const SESSIONS: [Session; 16] = [
        Session {
            what: "Wayland",
            env: WAYLAND,
            logind: ON_WAYLAND,
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "Wayland, an Xwayland runs",
            env: WAYLAND,
            logind: ON_WAYLAND,
            compositor: true,
            runs: Some(("Xwayland", "")),
            connects: 1,
        },
        Session {
            what: "Wayland, an Xwayland runs for another display",
            env: WAYLAND,
            logind: ON_WAYLAND,
            compositor: true,
            runs: Some(("Xwayland", "5")),
            connects: 0,
        },
        Session {
            what: "Wayland, in the background behind another person's session",
            env: WAYLAND,
            logind: Some(("no", "wayland")),
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "Wayland, and logind does not answer",
            env: WAYLAND,
            logind: None,
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "Wayland by logind's word alone",
            env: SILENT,
            logind: ON_WAYLAND,
            compositor: false,
            runs: None,
            connects: 0,
        },
        Session {
            what: "Wayland by logind's word alone, an Xwayland runs",
            env: SILENT,
            logind: ON_WAYLAND,
            compositor: false,
            runs: Some(("Xwayland", "")),
            connects: 1,
        },
        Session {
            what: "Wayland, in the environment of an X11 session before it",
            env: X11,
            logind: ON_WAYLAND,
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "Wayland by its compositor's socket alone",
            env: SILENT,
            logind: None,
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "a compositor started from a tty, which left the daemon DISPLAY alone",
            env: &[("XDG_SESSION_TYPE", "tty")],
            logind: None,
            compositor: true,
            runs: None,
            connects: 0,
        },
        Session {
            what: "X11",
            env: X11,
            logind: Some(("yes", "x11")),
            compositor: false,
            runs: None,
            connects: 1,
        },
        Session {
            what: "X11, in the environment of a Wayland session before it",
            env: WAYLAND,
            logind: Some(("yes", "x11")),
            compositor: false,
            runs: None,
            connects: 1,
        },
        Session {
            what: "X11 with a compositor in one of its windows",
            env: X11,
            logind: None,
            compositor: true,
            runs: None,
            connects: 1,
        },
        Session {
            what: "startx, which logind calls a tty",
            env: &[("XDG_SESSION_TYPE", "tty")],
            logind: Some(("yes", "tty")),
            compositor: false,
            runs: Some(("Xorg", "")),
            connects: 1,
        },
        Session {
            what: "a container that is given an X server it cannot see run",
            env: SILENT,
            logind: None,
            compositor: false,
            runs: None,
            connects: 1,
        },
        Session {
            what: "the virtual desktop beside a Wayland login screen",
            env: SILENT,
            logind: ON_WAYLAND,
            compositor: false,
            runs: Some(("Xvfb", "")),
            connects: 1,
        },
    ];

    /// `read` in a process of its own for every session of the table, and the
    /// connections it made there. `test` is the calling test's own name: this
    /// binary runs it again, and there it only reads.
    pub(crate) fn each_session(test: &str, read: impl FnOnce()) {
        sessions(test, read, |session| Some((session.connects, READ)));
    }

    /// [`each_session`], for a reader that has a rule of its own: `wants` says
    /// the connections and a word the read prints. `None` leaves a session out.
    pub(crate) fn sessions(
        test: &str,
        read: impl FnOnce(),
        wants: impl Fn(&Session) -> Option<(usize, &'static str)>,
    ) {
        if std::env::var_os(CHILD).is_some() {
            read();
            println!("{READ}");
            return;
        }
        let mut wrong = Vec::new();
        for session in SESSIONS {
            let Some((connects, word)) = wants(&session) else {
                continue;
            };
            let dir = tempfile::tempdir().unwrap();
            let (number, display) = display();
            // Every real session has this one beside its compositor's.
            let _bus = UnixListener::bind(dir.path().join("bus")).unwrap();
            let _compositor = session
                .compositor
                .then(|| UnixListener::bind(dir.path().join("wayland-0")).unwrap());
            let _server = session
                .runs
                .map(|(name, more)| Server::start(dir.path(), name, format!("{number}{more}")));
            let reads = reads(test, &session, dir.path(), number);
            let (made, said) = connections(&display, reads);
            if made != connects {
                wrong.push(format!("{}: {made} for {connects}", session.what));
            }
            if !said.contains(word) {
                wrong.push(format!("{}: it did not say {word}", session.what));
            }
        }
        assert!(wrong.is_empty(), "connections made: {wrong:#?}");
    }

    /// From here on logind names this account's session `to`, no longer
    /// `from`. For a `read` that lives through a change of the session.
    pub(crate) fn logind_changes(from: &str, to: &str) {
        let loginctl = Path::new(&std::env::var_os("PATH").unwrap()).join("loginctl");
        let was = std::fs::read_to_string(&loginctl).unwrap();
        assert!(was.contains(from), "{was}");
        std::fs::write(&loginctl, was.replace(from, to)).unwrap();
    }

    /// An X display that has no server: its number, and the socket.
    pub(crate) fn display() -> (u32, UnixListener) {
        // An abstract name, which an X client tries first: it needs no file in
        // `/tmp/.X11-unix`, and it ends with the process. Five digits: this
        // session's other display has six, so it is no other test's.
        (20_000..60_000)
            .find_map(|number| {
                let name = format!("/tmp/.X11-unix/X{number}");
                let name = SocketAddr::from_abstract_name(name).unwrap();
                Some((number, UnixListener::bind_addr(&name).ok()?))
            })
            .expect("a free display number")
    }

    /// How many connections `reads` makes until it ends, and what it printed.
    /// Each is closed with no answer.
    fn connections(display: &UnixListener, mut reads: Child) -> (usize, String) {
        display.set_nonblocking(true).unwrap();
        let mut made = 0;
        loop {
            // Asked first: what it left in the socket is counted.
            let ended = reads.try_wait().unwrap().is_some();
            while display.accept().is_ok() {
                made += 1;
            }
            if ended {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let out = reads.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success() && said.contains(READ),
            "it did not read: {said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (made, said)
    }

    /// This test binary's `test`, as `session`'s daemon finds itself. `dir` is
    /// its runtime folder and its whole `PATH`.
    fn reads(test: &str, session: &Session, dir: &Path, number: u32) -> Child {
        if let Some((active, kind)) = session.logind {
            // SAFETY: `geteuid` reads the caller's own credentials.
            let uid = unsafe { libc::geteuid() };
            let loginctl = dir.join("loginctl");
            let says = format!(
                "#!/bin/sh\ncase $1 in\nlist-sessions) echo '2 {uid} person seat0' ;;\n\
                 show-session) printf 'Id=2\\nUser={uid}\\nClass=user\\nActive={active}\\n\
                 Type={kind}\\n' ;;\nesac\n"
            );
            std::fs::write(&loginctl, says).unwrap();
            let runs = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&loginctl, runs).unwrap();
        }
        let mut reads = Command::new(std::env::current_exe().unwrap());
        for var in ["XDG_SESSION_TYPE", "WAYLAND_DISPLAY", "XAUTHORITY"] {
            reads.env_remove(var);
        }
        reads
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("DISPLAY", format!(":{number}"))
            .env("PATH", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .envs(session.env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// `read`, while the X server of `display` names a monitor as an Xwayland
    /// before 23.1 does. RandR 1.5 lets any client define one, and Xvfb has no
    /// `XWAYLAND` extension, so this monitor alone says it.
    pub(crate) fn as_an_old_xwayland<T>(display: &str, read: impl FnOnce() -> T) -> T {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::wrapper::ConnectionExt as _;
        let (conn, screen) = x11rb::connect(Some(display)).expect("the Xvfb");
        let root = conn.setup().roots[screen].root;
        conn.randr_query_version(1, 5).unwrap().reply().unwrap();
        let name = conn.intern_atom(false, b"XWAYLAND0").unwrap();
        let name = name.reply().unwrap().atom;
        let monitor = MonitorInfo {
            name,
            primary: false,
            automatic: false,
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            width_in_millimeters: 10,
            height_in_millimeters: 10,
            outputs: Vec::new(),
        };
        conn.randr_set_monitor(root, monitor).unwrap();
        conn.sync().unwrap();
        let read = read();
        conn.randr_delete_monitor(root, name).unwrap();
        conn.sync().unwrap();
        read
    }

    /// A process that `/proc` shows as the X server `name` of a display, until
    /// it is dropped.
    pub(crate) struct Server(Child);

    impl Server {
        pub(crate) fn start(dir: &Path, name: &str, number: String) -> Self {
            // A shell under that name, which waits for its standard input.
            let program = dir.join(name);
            std::os::unix::fs::symlink("/bin/sh", &program).unwrap();
            let server = Command::new(program)
                .args(["-c", "read _", &format!(":{number}")])
                .stdin(Stdio::piped())
                .spawn()
                .expect("the stand-in for an X server");
            Self(server)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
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
