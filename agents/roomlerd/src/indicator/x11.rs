// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-27 — the native consent panel on X11.
//!
//! Linux had no on-screen consent surface of any kind: `indicator/mod.rs`
//! stubs the whole module out there, so a device set to "Prompt on host" could
//! only be answered from a terminal. Phase 3.2 gave it the desktop companion;
//! this is the daemon drawing the prompt itself, which needs no second process
//! running, no login-session plumbing and no IPC.
//!
//! ## What this is NOT
//!
//! Only the PROMPT. The "Being viewed by …" banner on Linux stays with the
//! companion — it already works there, and a second implementation of a
//! long-lived always-on-top strip buys nothing that the fallback chain does
//! not already provide. A prompt is different: it is the thing standing
//! between a request and a session, so it is worth being able to raise with
//! nothing else installed.
//!
//! ## Where it does and does not appear
//!
//! Asked at each question, and never at the daemon's start (#2029,
//! [`super::x11_ask`]): the panel connects to the display for a question,
//! shows it, and closes the connection after it. Whether it is up is what the
//! X server says of the drawn window, not a `DISPLAY` sniff, because the
//! question is "can this process actually put a window up", and the two
//! diverge constantly:
//!
//! - **A per-user daemon under a graphical login** — works. `DISPLAY` and
//!   `XAUTHORITY` are inherited from the session.
//! - **A ROOT systemd daemon** (the `--system` flavour, and every headless
//!   node) — no `DISPLAY`, so `connect` fails and the caller falls through to
//!   the companion, which is started INTO the user's session. Correct: a root
//!   process reaching into someone's X session is not something to arrange by
//!   accident.
//! - **Wayland** — only through an Xwayland that already runs, because
//!   connecting would start one (#2029). With none running there is no panel,
//!   and the question goes to the companion. An override-redirect window on an
//!   Xwayland maps as a normal XWayland surface. It shows; it just cannot
//!   guarantee stacking above native Wayland clients. The protocol that could
//!   (`wlr-layer-shell`) is a Wayland one: mutter offers none, and KWin offers
//!   `zwlr_layer_shell_v1` only to a native Wayland client, never to an X11
//!   window (measured on Plasma 6.6.4, #2286). Better than nothing, and honest
//!   about it in the log.
//!
//! ⚠️ **X11 has no capture exclusion.** The Windows panel is invisible in the
//! outgoing video (`WDA_EXCLUDEFROMCAPTURE`); this one is not, and there is no
//! X protocol that would make it so. It is drawn ONLY while a prompt is
//! outstanding — before any media flows for that session — so the exposure is
//! bounded to a concurrent second session already in progress.
//!
//! ## Whose X server
//!
//! The panel uses the session's own X server, over the local socket of the
//! display that `DISPLAY` names, and nothing else ([`Display::connect`]):
//!
//! - never over TCP, so a display that names a host has no panel;
//! - the server runs as this daemon's account, as the kernel says of the
//!   connection ([`Server`]);
//! - or it runs as root, and logind names an active X11 session of this
//!   daemon's account on exactly that display ([`super::x11_session`]). Where
//!   the unit's user namespace has no number for root, the account is read
//!   outside it ([`super::x11_server`]);
//! - for a root daemon root's server counts where that session is anyone's, a
//!   login screen's too: its question is for whoever is at the screen, as the
//!   companion it starts is.
//!
//! What is not known in time is not taken, and the question goes to the next
//! surface.
//!
//! A server of this daemon's own account runs on while its person is not at the
//! screen: behind the login screen, or behind another person's desktop. A panel
//! there is up and nobody sees it, so where logind says that no session of the
//! account on that display is in front, the question goes to the next surface
//! too (#5299, [`Server::is_in_front`]). Where logind does not say, the panel is
//! shown as before.
//!
//! `ROOMLERD_CONSENT_PANEL_PER_QUESTION=0` is the kill switch, the behaviour
//! before #2029: the panel connects when the daemon starts and holds that
//! connection for as long as it runs ([`AtStart`]).

#![cfg(all(target_os = "linux", feature = "viewer-indicator-x11"))]

use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeGCAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, Drawable, EventMask,
    Gcontext, ImageFormat, MapState, PropMode, Rectangle, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::x11_ask::{Asking, Panel, Question, Surface, may_connect};
use super::x11_server::{Answer, Outside, WITHIN};
use super::x11_session::Logind;
use super::{ConsentSender, PromptView};
use crate::capture::NoXServer;

/// Panel geometry, in pixels. X11 core fonts are bitmap and DPI-naive, so
/// these are literal — matching how `indicator/win.rs` already works — and
/// the whole panel is scaled up as a picture on a HiDPI desktop ([`scale`]).
const W: u16 = 480;
const H: u16 = 236;
const PAD: i16 = 14;
const BTN_W: i16 = 108;
const BTN_H: i16 = 30;

/// FR-93 P6i — the panel's integer scale for an X display, from the
/// `RESOURCE_MANAGER` resources the desktop publishes for X11 clients:
/// `Xft.dpi` over 96, rounded, between 1 and 4; 1 when it is not set.
///
/// ⚠️ On a scaled Wayland desktop, Xwayland's root is in DEVICE pixels and an
/// X11 client is expected to scale itself (KDE's default, and GNOME at an
/// integer scale): drawn at 1×, this panel came out at about 9-px text on a
/// 4K desktop at KDE's 2.7× (`Xft.dpi` 259), legible only up close. Rounded,
/// not floored: 2.7 draws at 3, a little large rather than a third too small.
fn scale(resources: &str) -> u16 {
    let dpi = resources.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Xft.dpi")
            .then(|| value.trim().parse::<f32>().ok())
            .flatten()
    });
    match dpi {
        Some(d) if d.is_finite() && d > 0.0 => ((d / 96.0).round() as u16).clamp(1, 4),
        _ => 1,
    }
}

/// The scale this display asks for. `ROOMLERD_CONSENT_PANEL_SCALE` overrides
/// it (1 to 4); `1` is the kill switch, the panel as before P6i.
fn display_scale<C: Connection>(conn: &C, root: Window) -> u16 {
    if let Some(k) =
        tunnel_core::env::node_env("CONSENT_PANEL_SCALE").and_then(|v| v.trim().parse::<u16>().ok())
    {
        return k.clamp(1, 4);
    }
    conn.get_property(
        false,
        root,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        0,
        1 << 16,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .map_or(1, |r| scale(&String::from_utf8_lossy(&r.value)))
}

/// Nearest-neighbour `k`× of a 32-bit ZPixmap image `w` pixels wide with
/// rows `stride` bytes apart: crisp edges, every pixel a `k`×`k` block.
fn upscale(src: &[u8], w: usize, h: usize, stride: usize, k: usize) -> Vec<u8> {
    let out_row = w * k * 4;
    let mut out = vec![0u8; out_row * h * k];
    for y in 0..h {
        let row = &src[y * stride..y * stride + w * 4];
        let dst_row = &mut out[y * k * out_row..(y * k + 1) * out_row];
        for (x, px) in row.chunks_exact(4).enumerate() {
            for i in 0..k {
                dst_row[(x * k + i) * 4..(x * k + i) * 4 + 4].copy_from_slice(px);
            }
        }
        for r in 1..k {
            let (done, rest) = out.split_at_mut((y * k + r) * out_row);
            rest[..out_row].copy_from_slice(&done[y * k * out_row..(y * k + 1) * out_row]);
        }
    }
    out
}

// 0xRRGGBB, the X pixel format for a TrueColor visual.
const BG: u32 = 0x001E1E1E;
const FRAME: u32 = 0x00FF3333;
const TEXT: u32 = 0x00FFFFFF;
const MUTED: u32 = 0x00B0B0B0;
const APPROVE: u32 = 0x002E9E4F;
const DENY: u32 = 0x00FF3333;

/// How often the event loop wakes: drives the countdown and picks up
/// show/hide requests. X has no timer, and blocking in `wait_for_event` would
/// mean a prompt could not be raised from another thread.
const TICK: Duration = Duration::from_millis(120);

/// This panel, one of two ways (the module's kill switch).
#[derive(Clone)]
pub(super) enum Inner {
    PerQuestion(Panel<Display>),
    AtStart(AtStart),
}

impl Inner {
    pub(super) fn new(consent_tx: ConsentSender) -> Result<Self> {
        Self::on(
            Display::ours(),
            super::panel_opens_for_a_question(),
            consent_tx,
        )
    }

    /// The panel on `display`, connecting for each question or, as before
    /// #2029, now.
    fn on(display: Display, per_question: bool, consent_tx: ConsentSender) -> Result<Self> {
        if display_is_our_own_virtual_desktop() {
            anyhow::bail!(
                "this host's X display is the daemon's own virtual desktop — \
                 its only viewer is a remote controller, so it is not a place \
                 to ask for consent"
            );
        }
        if !per_question {
            return AtStart::new(display, consent_tx).map(Self::AtStart);
        }
        tracing::info!(
            "x11 consent panel: the display is asked for at each question, and nothing is \
             connected until then (#2029)"
        );
        Ok(Self::PerQuestion(Panel::new(display, consent_tx)))
    }

    /// Put `view` up, or say why not ([`Asking::answer`]). Nothing here waits.
    pub(super) fn start(&self, view: PromptView) -> Asking {
        match self {
            Self::PerQuestion(panel) => panel.start(view),
            Self::AtStart(panel) => Asking::Told(panel.prompt(view)),
        }
    }

    pub(super) fn dismiss(&self, session_hex: &str) {
        match self {
            Self::PerQuestion(panel) => panel.dismiss(session_hex),
            Self::AtStart(panel) => panel.dismiss(session_hex),
        }
    }
}

/// The X display a question's panel connects to, as this environment names
/// it: read at each question.
pub(super) struct Display {
    var: Var,
    server: Server,
}

/// Whose X server the panel may be on: how the account that a connection's
/// server runs as is read, the daemon's own, and who knows the sessions.
struct Server {
    uid: fn(&UnixStream) -> std::io::Result<u32>,
    own: u32,
    /// How the account is read where this user namespace has no number for it.
    outside: Outside,
    logind: Logind,
}

/// Why a server is not taken for the session's own.
#[derive(Debug, PartialEq, Eq)]
enum NotOurs {
    /// It runs as this account.
    Another(u32),
    /// Root runs it, and this daemon's account, or for a root daemon anyone, has
    /// no active X11 session on its display.
    NoSession,
    /// It is this daemon's account's, whose session on it is behind another one.
    Behind,
    /// Whom it runs as is not known, and why.
    NotKnown(String),
}

impl Server {
    fn ours() -> Self {
        Self {
            uid: server_uid,
            // SAFETY: geteuid reads our own credentials; it cannot fail.
            own: unsafe { libc::geteuid() },
            outside: Outside::ours(),
            logind: Logind::ours(),
        }
    }

    /// Whether this is a root daemon.
    fn is_roots(&self) -> bool {
        self.own == 0
    }

    /// Whether the server of `display` behind `connection` is the session's
    /// own: it runs as this daemon's account (an Xwayland, or an Xorg that the
    /// person's own login started), or as root (an Xorg that the login screen
    /// started) with an active X11 session of that account on the display, or
    /// for a root daemon of anyone. One whose account or session cannot be read
    /// is not. By `by`.
    fn is_ours(&self, connection: &UnixStream, display: &str, by: Instant) -> Result<(), NotOurs> {
        let not_known = |why: &str| {
            NotOurs::NotKnown(format!(
                "whom the server of this X display runs as is not known: {why}"
            ))
        };
        let here = (self.uid)(connection).map_err(|e| not_known(&e.to_string()))?;
        if here != 0 {
            // The overflow uid stands for every account this user namespace has
            // no number for, so it is no account's own.
            if here == self.own && here != self.outside.overflow_uid {
                return Ok(());
            }
            match self.outside.uid(connection, here, by) {
                Answer::Uid(0) => {}
                Answer::Uid(uid) => return Err(NotOurs::Another(uid)),
                Answer::NotAsked => return Err(NotOurs::Another(here)),
                Answer::Late => {
                    return Err(not_known(
                        "the service manager's unit that reads it did not answer in time",
                    ));
                }
                Answer::NotStarted => {
                    return Err(not_known(
                        "the service manager's unit that reads it did not start, or it failed",
                    ));
                }
            }
        }
        // Root runs it. A root daemon's question is for whoever is at the
        // screen, as its companion is.
        let whose = (!self.is_roots()).then_some(self.own);
        match self.logind.has_session(whose, display, by) {
            Ok(true) => Ok(()),
            Ok(false) => Err(NotOurs::NoSession),
            Err(why) => Err(NotOurs::NotKnown(format!(
                "root runs the server of this X display, and whose session is on it is not \
                 known: {why}"
            ))),
        }
    }

    /// #5299 — whether a question on `display`, a server that
    /// [`Server::is_ours`], is in front of its person: not where logind names
    /// sessions of this account on it, `wayland` ones or X11 ones, and none of
    /// them is active. A root daemon's server is one with an active session
    /// already. Not known within [`FRONT_WITHIN`], or by `by`, it is taken to be.
    fn is_in_front(&self, display: &str, wayland: bool, by: Instant) -> Result<(), NotOurs> {
        if self.is_roots() {
            return Ok(());
        }
        let by = by.min(Instant::now() + FRONT_WITHIN);
        match self.logind.is_behind(self.own, display, wayland, by) {
            Ok(true) => Err(NotOurs::Behind),
            Ok(false) => Ok(()),
            Err(why) => {
                tracing::debug!(
                    %why,
                    "x11 consent panel: whether its session is in front is not known"
                );
                Ok(())
            }
        }
    }
}

/// How long a question waits to hear whether its session is in front. The panel
/// still comes up when that is not known, so it leaves the connect its time.
const FRONT_WITHIN: Duration = Duration::from_millis(500);

/// The account that the server of `connection` ran as when it began to listen,
/// from the kernel (`SO_PEERCRED`).
pub(super) fn server_uid(connection: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let size = size_of::<libc::ucred>();
    let mut len = size as libc::socklen_t;
    // SAFETY: the socket is open for the length of the call, and `cred` and
    // `len` are a `ucred` and its size, which is what SO_PEERCRED writes.
    let got = unsafe {
        libc::getsockopt(
            connection.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if got != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len as usize != size {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(cred.uid)
}

/// One variable of an environment, by its name.
type Var = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

impl Display {
    fn ours() -> Self {
        Self {
            var: Box::new(|name| std::env::var(name).ok()),
            server: Server::ours(),
        }
    }

    fn name(&self) -> Option<String> {
        (self.var)("DISPLAY")
    }

    /// Connect to the session's own X server, over the local socket of the
    /// display (the module docs' "Whose X server"). One warning where there is
    /// a server and it is known to run as another account. For `a_question` its
    /// session is in front, too: the kill switch's connect at the daemon's start
    /// is for whenever one comes.
    fn connect(&self, a_question: bool) -> Result<(RustConnection, usize), String> {
        let name = self.name().ok_or("this process has no DISPLAY")?;
        // One time for both of its sockets.
        let by = Instant::now() + WITHIN;
        let is_ours = |connection: &UnixStream| {
            self.server.is_ours(connection, &name, by)?;
            if a_question {
                self.server.is_in_front(&name, self.on_wayland(), by)?;
            }
            Ok(())
        };
        crate::capture::x_connect_local(&name, is_ours).map_err(|none| match none {
            NoXServer::NotTaken(NotOurs::NotKnown(why)) => why,
            NoXServer::NotTaken(NotOurs::NoSession) => {
                let whose = if self.server.is_roots() {
                    ""
                } else {
                    " of this account"
                };
                format!(
                    "root runs the server of this X display, and logind names no active X11 \
                     session{whose} on it"
                )
            }
            NoXServer::NotTaken(NotOurs::Behind) => {
                "this account's session on this X display is not at the screen: the login screen \
                 or another session is in front of it"
                    .into()
            }
            NoXServer::NotTaken(NotOurs::Another(uid)) => {
                let why = format!("the server of this X display runs as uid {uid}");
                tracing::warn!(
                    display = %name, %why,
                    "x11 consent panel: the server of this X display is not the session's own, \
                     so the panel is not shown on it"
                );
                why
            }
            NoXServer::Failed(why) => format!("connecting to the X display failed: {why}"),
        })
    }

    /// Whether this environment is a Wayland session's.
    fn on_wayland(&self) -> bool {
        crate::xwayland::wayland_session(
            (self.var)("XDG_SESSION_TYPE").as_deref(),
            (self.var)("WAYLAND_DISPLAY").as_deref(),
        )
    }
}

impl Surface for Display {
    type Screen = (RustConnection, usize);

    fn open(&self) -> Result<Self::Screen, String> {
        let display = self.name();
        may_connect(
            (self.var)("XDG_SESSION_TYPE").as_deref(),
            (self.var)("WAYLAND_DISPLAY").as_deref(),
            display.as_deref(),
            crate::xwayland::xwayland_serves,
        )?;
        self.connect(true)
    }

    fn show(&self, (conn, screen_num): &Self::Screen, question: &Question) -> Result<(), String> {
        run(conn, *screen_num, question).map_err(|e| format!("{e:#}"))
    }
}

/// Whose questions [`run`] draws.
trait Asks {
    /// One question, whose connection ends with it, or every question the
    /// daemon asks for as long as it runs.
    const ONE: bool;
    /// The question to show now, and whether to paint it again.
    fn now(&self) -> (Option<PromptView>, bool);
    /// The person's click.
    fn answered(&self, allow: bool);
    /// The question is on the screen. `false`: take it down again.
    fn up(&self) -> bool;
}

impl Asks for Question {
    const ONE: bool = true;
    fn now(&self) -> (Option<PromptView>, bool) {
        (self.view(), false)
    }
    fn answered(&self, allow: bool) {
        Question::answered(self, allow);
    }
    fn up(&self) -> bool {
        Question::up(self)
    }
}

/// Every question of a panel that connected at the daemon's start.
struct ForLife {
    shared: Arc<Mutex<Shared>>,
    consent_tx: ConsentSender,
}

impl Asks for ForLife {
    const ONE: bool = false;
    fn now(&self) -> (Option<PromptView>, bool) {
        let mut s = self.shared.lock().unwrap();
        let dirty = std::mem::take(&mut s.dirty);
        (s.prompt.clone(), dirty)
    }
    fn answered(&self, allow: bool) {
        // Take the id and clear the prompt in ONE borrow, so a double-click
        // cannot answer twice.
        let session = {
            let mut s = self.shared.lock().unwrap();
            s.dirty = true;
            match s.prompt.take() {
                Some(v) => v.session_hex,
                None => return,
            }
        };
        // Report, never resolve: the broker is the single decision point, and
        // it applies the live-prompt gate.
        let _ = self.consent_tx.try_send((session, allow));
    }
    fn up(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct Shared {
    prompt: Option<PromptView>,
    /// Set by [`AtStart::dismiss`] / a click, read by the loop.
    dirty: bool,
}

impl super::Slot for Shared {
    fn holds(&self) -> bool {
        self.prompt.is_some()
    }
    fn fill(&mut self, view: PromptView) {
        self.prompt = Some(view);
        self.dirty = true;
    }
}

/// The panel as before #2029 (`ROOMLERD_CONSENT_PANEL_PER_QUESTION=0`): it
/// connects when the daemon starts, and keeps that connection for its life.
#[derive(Clone)]
pub(super) struct AtStart {
    shared: Arc<Mutex<Shared>>,
    /// Whether the X thread is up. A dead thread must report no panel from
    /// `prompt` so the caller falls through to the companion rather than
    /// waiting on a panel nobody will draw.
    alive: Arc<AtomicBool>,
}

// RETIRED-NAME-ANCHOR(24): `ROOMLER_AGENT_VIRTUAL_DESKTOP` is the RETIRED
// spelling. FR-21 P3 kept it working; FR-46 P2b stopped, after every host that
// set one had been migrated. It is still named here because the guard below is
// what a virtual-desktop host depends on, and the tests feed the retired name
// in to prove it now does nothing.
/// ⚠️ FR-27, field-measured on `mars` + `jupiter` 2026-08-29: a
/// virtual-desktop host is NOT an attended host, even though
/// it has a perfectly good X display.
///
/// The daemon starts that Xvfb itself so a headless server can be
/// remote-controlled, so the display's ONLY viewer is a remote controller —
/// which makes it the worst possible place to ask "may this remote controller
/// in?". Two concrete failures, both observed:
///
///   * With nobody attached, the panel is drawn where no human can see it, and
///     the agent reports `native=true have_surface=true`. The session then dies
///     `timeout` — "nobody answered" — when the truthful answer is
///     `no_prompt_surface`, "there was nobody to ask". Those have different
///     fixes, and telling them apart is the whole point of finding 3.
///   * With somebody attached, it is worse than useless: viewer A, already in
///     a session, sees and can click **Approve** on viewer B's prompt. The
///     party being asked for permission is the party asking.
///
/// So the virtual desktop is declined as a PROMPT surface. It stays a fine
/// place for the "being viewed" banner (the companion owns that on Linux
/// today), and a real X session on the same host is unaffected — this reads
/// the daemon's own configuration, not the display.
fn display_is_our_own_virtual_desktop() -> bool {
    // The SAME question `app.rs` asks before starting one, so the same
    // function (`virtual_desktop::requested`), never a second copy.
    //
    // Two copies did disagree. A hand-rolled pair of env names here skipped
    // `node_env`'s middle arm (`ROOMLER_NODE_`) and, more importantly, its
    // config fallback — so the knob set through the S2 config surface
    // (`roomler config`, the way an operator is told to set it) was visible to
    // app.rs and invisible here.
    crate::virtual_desktop::requested()
}

impl AtStart {
    fn new(display: Display, consent_tx: ConsentSender) -> Result<Self> {
        // Probe by CONNECTING. `DISPLAY` being set proves nothing (a stale
        // value in a service environment is common) and its absence is the
        // normal state for the root daemon, where falling back is right.
        let (conn, screen_num) = display.connect(false).map_err(|why| anyhow!(why))?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let alive = Arc::new(AtomicBool::new(true));

        let questions = ForLife {
            shared: shared.clone(),
            consent_tx,
        };
        let alive_for_thread = alive.clone();
        std::thread::Builder::new()
            .name("roomler-consent-x11".into())
            .spawn(move || {
                if let Err(e) = run(&conn, screen_num, &questions) {
                    tracing::warn!(error = %format!("{e:#}"), "x11 consent panel exited");
                }
                // Say so, so the NEXT prompt takes the companion path instead
                // of a window that will never be drawn.
                alive_for_thread.store(false, Ordering::SeqCst);
            })
            .context("spawning the x11 consent thread")?;

        tracing::info!("x11 consent panel available");
        Ok(Self { shared, alive })
    }

    /// #4164 — busy while another question is up, no panel once the X thread
    /// has ended, whatever it held ([`super::panel_takes`]).
    fn prompt(&self, view: PromptView) -> Result<(), super::NotShown> {
        super::panel_takes(|| self.alive.load(Ordering::SeqCst), &self.shared, view)
    }

    fn dismiss(&self, session_hex: &str) {
        let mut s = self.shared.lock().unwrap();
        if s.prompt.as_ref().map(|p| p.session_hex.as_str()) != Some(session_hex) {
            return;
        }
        s.prompt = None;
        s.dirty = true;
    }
}

fn approve_rect() -> (i16, i16, u16, u16) {
    (
        W as i16 - PAD - BTN_W,
        H as i16 - PAD - BTN_H,
        BTN_W as u16,
        BTN_H as u16,
    )
}

fn deny_rect() -> (i16, i16, u16, u16) {
    let (ax, ay, aw, ah) = approve_rect();
    (ax - 8 - BTN_W, ay, aw, ah)
}

fn hit(r: (i16, i16, u16, u16), x: i16, y: i16) -> bool {
    x >= r.0 && x < r.0 + r.2 as i16 && y >= r.1 && y < r.1 + r.3 as i16
}

/// Draw `asks`' questions on `conn`, one window for all of them: until the one
/// question is over ([`Asks::ONE`]), whose caller then closes the connection, or
/// for as long as the connection holds.
fn run<C: Connection, A: Asks>(conn: &C, screen_num: usize, asks: &A) -> Result<()> {
    let screen = &conn.setup().roots[screen_num];
    let win: Window = conn.generate_id()?;
    // FR-93 P6i — the panel at the desktop's scale: the same 1× drawing,
    // shown k× (see `scale`).
    let k = display_scale(conn, screen.root);
    let depth = screen.root_depth;

    // `override_redirect` keeps the window manager out of it entirely: no
    // decorations, no reparenting, no placement policy. That is what makes it
    // behave like an overlay rather than an app window — and on a bare X
    // session with no WM running at all, it is the only thing that works.
    let x = ((screen.width_in_pixels as i32 - (W * k) as i32) / 2) as i16;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        x,
        (48 * k) as i16,
        W * k,
        H * k,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(BG)
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_RELEASE),
    )?;

    // Belt and braces for the compositors that DO honour hints on an
    // override-redirect window: say this is a notification and ask to be kept
    // above. Failures are ignored — the override-redirect above is the part
    // that actually carries.
    if let (Ok(wtype), Ok(notif), Ok(state), Ok(above)) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE"),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_NOTIFICATION"),
        conn.intern_atom(false, b"_NET_WM_STATE"),
        conn.intern_atom(false, b"_NET_WM_STATE_ABOVE"),
    ) && let (Ok(wtype), Ok(notif), Ok(state), Ok(above)) =
        (wtype.reply(), notif.reply(), state.reply(), above.reply())
    {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wtype.atom,
            AtomEnum::ATOM,
            &[notif.atom],
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            state.atom,
            AtomEnum::ATOM,
            &[above.atom],
        );
    }

    let font = open_font(conn)?;
    let gc: Gcontext = conn.generate_id()?;
    conn.create_gc(
        gc,
        win,
        &CreateGCAux::new()
            .foreground(TEXT)
            .background(BG)
            .font(font),
    )?;
    // FR-93 P6i — scaled, the panel is drawn at 1× into this canvas and
    // copied up onto the window; at 1× it is drawn on the window directly.
    let canvas = if k > 1 {
        let pm = conn.generate_id()?;
        conn.create_pixmap(depth, pm, win, W, H)?;
        Some(pm)
    } else {
        None
    };
    if k > 1 {
        tracing::info!(
            scale = k,
            "x11 consent panel scaled for a HiDPI desktop (FR-93 P6i)"
        );
    }
    conn.flush()?;

    let mut mapped = false;
    let mut said_up = false;
    let mut last_secs = u64::MAX;
    loop {
        // Drain X events first — a click must not wait out a tick.
        while let Some(ev) = conn.poll_for_event()? {
            match ev {
                Event::Expose(_) => {
                    last_secs = u64::MAX; // force a repaint below
                }
                Event::ButtonRelease(e) => {
                    // The buttons are laid out at 1×; a scaled panel's click
                    // is mapped back there.
                    let (ex, ey) = (e.event_x / k as i16, e.event_y / k as i16);
                    let allow = if hit(approve_rect(), ex, ey) {
                        true
                    } else if hit(deny_rect(), ex, ey) {
                        false
                    } else {
                        continue;
                    };
                    asks.answered(allow);
                }
                _ => {}
            }
        }

        let (view, dirty) = asks.now();

        match (&view, mapped) {
            (Some(_), false) => {
                conn.map_window(win)?;
                // Re-assert stacking on every raise: something else may have
                // come to the top since the last prompt.
                conn.configure_window(
                    win,
                    &x11rb::protocol::xproto::ConfigureWindowAux::new()
                        .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
                )?;
                mapped = true;
                last_secs = u64::MAX;
            }
            (None, true) => {
                conn.unmap_window(win)?;
                // FR-93 P6a — flushed here, because nothing after it flushes:
                // the only other flush is the repaint below, and with no prompt
                // there is none. Unflushed, the unmap sat in x11rb's buffer and
                // the panel stayed on screen, frozen on its last countdown,
                // after the person had answered it (the FR-93 lab's GNOME 50,
                // through Xwayland).
                conn.flush()?;
                mapped = false;
            }
            _ => {}
        }

        if let Some(v) = &view {
            let secs = v
                .expires_at
                .saturating_duration_since(Instant::now())
                .as_secs();
            // Repaint only when the displayed second changes: a full redraw at
            // 8 fps to show the same number is flicker for nothing.
            if secs != last_secs || dirty {
                last_secs = secs;
                paint(conn, canvas.unwrap_or(win), gc, v, secs)?;
                if let Some(pm) = canvas {
                    blit(conn, pm, win, gc, k, depth)?;
                }
                conn.flush()?;
            }
        }

        if A::ONE {
            // #2029 — the question is over, and its panel off the screen: the
            // connection closes with it.
            if view.is_none() {
                return Ok(());
            }
            // And the panel counts as up once the server says that the drawn
            // window is on the screen, not once it was asked for.
            if !said_up {
                let window = conn.get_window_attributes(win)?.reply()?;
                if window.map_state != MapState::VIEWABLE {
                    return Err(anyhow!(
                        "the X server did not put the panel's window on the screen"
                    ));
                }
                said_up = true;
                if !asks.up() {
                    conn.unmap_window(win)?;
                    conn.flush()?;
                    return Ok(());
                }
            }
        }

        std::thread::sleep(TICK);
    }
}

/// Open a readable font, preferring something proportional and falling back to
/// the one font every X server is required to have.
///
/// Core X fonts, not Xft: `x11rb` has no Xft binding, and pulling a
/// client-side font stack into the daemon to draw six lines of text would cost
/// more than it returns. `fixed` is ugly and always present, which is the
/// right last resort for a prompt that must not fail to appear.
fn open_font<C: Connection>(conn: &C) -> Result<x11rb::protocol::xproto::Font> {
    const CANDIDATES: &[&[u8]] = &[
        b"-*-dejavu sans-medium-r-normal--14-*-*-*-*-*-iso10646-1",
        b"-*-helvetica-medium-r-normal--14-*-*-*-*-*-iso8859-1",
        b"-*-liberation sans-medium-r-normal--14-*-*-*-*-*-*-*",
        b"9x15",
        b"fixed",
    ];
    for name in CANDIDATES {
        let font = conn.generate_id()?;
        // `open_font` is asynchronous; only a round-trip proves the server
        // actually matched something.
        if conn.open_font(font, name).is_ok()
            && conn.query_font(font).is_ok_and(|c| c.reply().is_ok())
        {
            return Ok(font);
        }
    }
    Err(anyhow!("no usable X core font (not even `fixed`)"))
}

/// FR-93 P6i — the 1× canvas, `k`× onto the window: read back as a 32-bit
/// ZPixmap, scaled up, and written in requests the server will take (a 4K
/// desktop's 3× panel is ~4 MB, past a server's default request size).
fn blit<C: Connection>(
    conn: &C,
    canvas: Drawable,
    win: Window,
    gc: Gcontext,
    k: u16,
    depth: u8,
) -> Result<()> {
    let img = conn
        .get_image(ImageFormat::Z_PIXMAP, canvas, 0, 0, W, H, !0)?
        .reply()?;
    let (w, h, k) = (W as usize, H as usize, k as usize);
    let stride = img.data.len() / h;
    if stride < w * 4 {
        return Err(anyhow!(
            "the panel's canvas is not a 32-bit image ({stride} bytes a row for {w} pixels)"
        ));
    }
    let big = upscale(&img.data, w, h, stride, k);
    let row = w * k * 4;
    let rows_per = (conn.maximum_request_bytes().saturating_sub(64) / row).max(1);
    let mut y = 0;
    while y < h * k {
        let n = rows_per.min(h * k - y);
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            win,
            gc,
            (w * k) as u16,
            n as u16,
            0,
            y as i16,
            0,
            depth,
            &big[y * row..(y + n) * row],
        )?;
        y += n;
    }
    Ok(())
}

fn paint<C: Connection>(
    conn: &C,
    win: Drawable,
    gc: Gcontext,
    v: &PromptView,
    secs: u64,
) -> Result<()> {
    let fill = |color: u32, x: i16, y: i16, w: u16, h: u16| -> Result<()> {
        conn.change_gc(gc, &ChangeGCAux::new().foreground(color))?;
        conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x,
                y,
                width: w,
                height: h,
            }],
        )?;
        Ok(())
    };
    // `image_text8` draws the BASELINE at y, so every call below passes a
    // baseline, not a box top — the single most common way to lose a line of
    // text off the top of an X window.
    let text = |color: u32, x: i16, baseline: i16, s: &str| -> Result<()> {
        conn.change_gc(gc, &ChangeGCAux::new().foreground(color).background(BG))?;
        // Core fonts are 8-bit; a non-Latin-1 display name would otherwise
        // abort the whole paint. Substituting keeps the prompt on screen,
        // which matters more than rendering every glyph.
        let bytes: Vec<u8> = s
            .chars()
            .map(|c| if (c as u32) < 256 { c as u8 } else { b'?' })
            .take(120)
            .collect();
        conn.image_text8(win, gc, x, baseline, &bytes)?;
        Ok(())
    };

    fill(BG, 0, 0, W, H)?;
    // 1px frame, as four rectangles — X has no "draw rect outline" that
    // respects a 1px line width consistently across servers.
    fill(FRAME, 0, 0, W, 1)?;
    fill(FRAME, 0, H as i16 - 1, W, 1)?;
    fill(FRAME, 0, 0, 1, H)?;
    fill(FRAME, W as i16 - 1, 0, 1, H)?;

    let mut y = PAD + 16;
    text(TEXT, PAD, y, &v.title)?;
    y += 24;
    text(TEXT, PAD, y, &v.lead)?;
    y += 22;
    if !v.org.is_empty() {
        text(MUTED, PAD, y, &format!("On behalf of {}", v.org))?;
        y += 20;
    }
    if !v.detail.is_empty() {
        text(TEXT, PAD, y, &v.detail)?;
        y += 20;
    }
    if !v.permissions.is_empty() {
        text(MUTED, PAD, y, &format!("Permissions: {}", v.permissions))?;
    }

    let (dx, dy, dw, dh) = deny_rect();
    let (ax, ay, aw, ah) = approve_rect();
    text(
        MUTED,
        PAD,
        ay + 20,
        &format!("Expires in {}", super::format_countdown(secs)),
    )?;
    fill(DENY, dx, dy, dw, dh)?;
    text(TEXT, dx + 34, dy + 20, "Deny")?;
    fill(APPROVE, ax, ay, aw, ah)?;
    text(TEXT, ax + 24, ay + 20, "Approve")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Display, FRONT_WITHIN, Inner, NotOurs, Server, Surface as _, WITHIN,
        display_is_our_own_virtual_desktop, server_uid,
    };
    use crate::indicator::NotShown;
    use crate::indicator::x11_server::Outside;
    use crate::indicator::x11_server::stand_in::{ALL, StandIn};
    use crate::indicator::x11_session::{Logind, stand_in::Session};
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AccessControl, ConnectionExt as _, MapState};
    use x11rb::rust_connection::RustConnection;

    /// FR-93 P6i — the scale comes from `Xft.dpi`, rounded, between 1 and 4,
    /// and from that exact key only.
    #[test]
    fn the_panel_scales_with_xft_dpi() {
        use super::scale;
        assert_eq!(scale(""), 1, "no resources: 1x");
        assert_eq!(scale("Xft.antialias:\t1\nXft.dpi:\t96\n"), 1);
        assert_eq!(
            scale("Xcursor.size:\t64\nXft.dpi:\t192\n"),
            2,
            "GNOME at 2x"
        );
        assert_eq!(
            scale("Xft.dpi:\t259\nXft.hinting:\t1\n"),
            3,
            "KDE at 2.7x: rounded, not floored"
        );
        assert_eq!(scale("Xft.dpi: 120"), 1, "1.25x stays at 1");
        assert_eq!(scale("Xft.dpi:\t1000"), 4, "capped");
        assert_eq!(scale("Xft.dpi:\tnonsense"), 1);
        assert_eq!(scale("Xft.dpi.extra:\t300"), 1, "only the exact key");
    }

    /// Nearest-neighbour: every pixel becomes a k×k block, and a padded
    /// source row's padding is not copied.
    #[test]
    fn the_upscale_makes_each_pixel_a_block() {
        use super::upscale;
        // 2×1, a 12-byte stride: pixels A and B, then 4 bytes of padding.
        let src = [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0];
        let (a, b) = ([1u8, 2, 3, 4], [5u8, 6, 7, 8]);
        let row: Vec<u8> = [a, a, b, b].concat();
        assert_eq!(upscale(&src, 2, 1, 12, 2), [row.clone(), row].concat());
    }

    /// Whether this is the lane with a real X server (`ROOMLERD_TEST_X11=1`,
    /// which makes a missing server a failure).
    fn on_the_x11_lane() -> bool {
        let on = std::env::var("ROOMLERD_TEST_X11").as_deref() == Ok("1");
        if !on {
            eprintln!("ROOMLERD_TEST_X11 unset — skipping (the Xvfb lane sets it)");
        }
        on
    }

    fn question(id: &str) -> crate::indicator::PromptView {
        crate::indicator::PromptView {
            session_hex: id.into(),
            title: "Remote control request".into(),
            lead: "the lane is requesting to control this device.".into(),
            detail: String::new(),
            permissions: "VIEW".into(),
            org: String::new(),
            expires_at: Instant::now() + Duration::from_secs(300),
        }
    }

    /// What `panel` answers `view`.
    fn ask(
        panel: &Inner,
        view: crate::indicator::PromptView,
    ) -> Result<(), crate::indicator::NotShown> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(panel.start(view).answer())
    }

    fn soon(holds: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if holds() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        holds()
    }

    /// A second client of the lane's X server, as a compositor sees it: the
    /// panel is the root's override-redirect child of its own size.
    struct Onlooker(x11rb::rust_connection::RustConnection, usize);

    impl Onlooker {
        fn new() -> Self {
            Self::of(None)
        }
        fn of(display: Option<&str>) -> Self {
            let (conn, screen) = x11rb::connect(display).expect("a second X connection");
            Self(conn, screen)
        }
        fn sees_the_panel(&self) -> bool {
            self.panel(1).is_some()
        }
        /// Where the panel is on the screen, drawn `k` times its size: its
        /// top left corner.
        fn panel(&self, k: u16) -> Option<(i16, i16)> {
            use super::{H, W};
            let Self(conn, screen) = self;
            let root = conn.setup().roots[*screen].root;
            let tree = conn.query_tree(root).unwrap().reply().unwrap();
            tree.children.into_iter().find_map(|w| {
                let (Ok(a), Ok(g)) = (
                    conn.get_window_attributes(w).unwrap().reply(),
                    conn.get_geometry(w).unwrap().reply(),
                ) else {
                    return None; // It went away between the two reads.
                };
                let up = a.override_redirect
                    && g.width == W * k
                    && g.height == H * k
                    && a.map_state == MapState::VIEWABLE;
                up.then_some((g.x, g.y))
            })
        }
    }

    /// What is behind a [`Socket`].
    #[derive(Clone, Copy, PartialEq)]
    enum Behind {
        /// The lane's X server.
        TheLane,
        /// The same, which never hears that a window is to be put up.
        TheLaneWithoutMaps,
        /// Nothing: a server that takes a connection and never answers.
        Nobody,
    }

    /// A display of a test's own, by its number: a socket that counts the
    /// connections made and open, and the bytes a server that never answers
    /// was sent.
    struct Socket {
        number: u32,
        made: Arc<AtomicUsize>,
        open: Arc<AtomicUsize>,
        heard: Arc<AtomicUsize>,
        file: Option<String>,
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            if let Some(file) = &self.file {
                let _ = std::fs::remove_file(file);
            }
        }
    }

    impl Socket {
        fn new(behind: Behind) -> Self {
            // An abstract name, which an X client tries first: it needs no file
            // in `/tmp/.X11-unix`, and it ends with the process.
            let (number, listener) = (20_000..60_000)
                .find_map(|number| {
                    let name = format!("/tmp/.X11-unix/X{number}");
                    let name = SocketAddr::from_abstract_name(name).unwrap();
                    Some((number, UnixListener::bind_addr(&name).ok()?))
                })
                .expect("a free display number");
            Self::serve(number, listener, None, behind)
        }

        /// The file of display `number`, which an X client tries when the
        /// abstract name does not do. Its folder is the lane's X server's.
        fn file(number: u32, behind: Behind) -> Self {
            let file = format!("/tmp/.X11-unix/X{number}");
            let _ = std::fs::remove_file(&file);
            let listener = UnixListener::bind(&file).expect("the display's file");
            Self::serve(number, listener, Some(file), behind)
        }

        fn serve(
            number: u32,
            listener: UnixListener,
            file: Option<String>,
            behind: Behind,
        ) -> Self {
            let lane = (behind != Behind::Nobody).then(lanes_socket);
            let socket = Self {
                number,
                made: Arc::default(),
                open: Arc::default(),
                heard: Arc::default(),
                file,
            };
            let (made, open) = (socket.made.clone(), socket.open.clone());
            let heard = socket.heard.clone();
            std::thread::spawn(move || {
                for client in listener.incoming() {
                    let mut client = client.unwrap();
                    made.fetch_add(1, SeqCst);
                    open.fetch_add(1, SeqCst);
                    let (open, lane, heard) = (open.clone(), lane.clone(), heard.clone());
                    std::thread::spawn(move || {
                        if let Some(lane) = lane {
                            let server = UnixStream::connect(lane).unwrap();
                            let (mut from, mut to) =
                                (server.try_clone().unwrap(), client.try_clone().unwrap());
                            std::thread::spawn(move || std::io::copy(&mut from, &mut to));
                            if behind == Behind::TheLaneWithoutMaps {
                                let _ = without_maps(&mut client, &mut &server);
                            } else {
                                let _ = std::io::copy(&mut client, &mut &server);
                            }
                            let _ = server.shutdown(std::net::Shutdown::Both);
                        } else {
                            let mut some = [0; 512];
                            while let Ok(n @ 1..) = client.read(&mut some) {
                                heard.fetch_add(n, SeqCst);
                            }
                        }
                        open.fetch_sub(1, SeqCst);
                    });
                }
            });
            socket
        }

        /// A desktop of `session_type` whose DISPLAY is this socket.
        fn display(&self, session_type: &'static str) -> Display {
            desktop(session_type, format!(":{}", self.number))
        }

        /// The connections made, and the ones open.
        fn count(&self) -> (usize, usize) {
            (self.made.load(SeqCst), self.open.load(SeqCst))
        }
    }

    /// A client's requests, each `MapWindow` as a `NoOperation` of its length,
    /// so every other request keeps its number and its answer.
    fn without_maps(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
        const MAP_WINDOW: u8 = 8;
        const NO_OPERATION: u8 = 127;
        let len = |b: &[u8]| usize::from(u16::from_ne_bytes([b[0], b[1]]));
        // The setup: 12 bytes, then the cookie's name and data, each padded.
        let mut setup = [0; 12];
        from.read_exact(&mut setup)?;
        let cookie = len(&setup[6..]).next_multiple_of(4) + len(&setup[8..]).next_multiple_of(4);
        to.write_all(&setup)?;
        std::io::copy(&mut from.take(cookie as u64), to)?;
        loop {
            // The opcode, a byte of data, and the length in words of four.
            let mut head = [0; 4];
            from.read_exact(&mut head)?;
            let words = len(&head[2..]);
            assert_ne!(words, 0, "the panel sends no BIG-REQUESTS");
            if head[0] == MAP_WINDOW {
                head[0] = NO_OPERATION;
            }
            to.write_all(&head)?;
            std::io::copy(&mut from.take(words as u64 * 4 - 4), to)?;
        }
    }

    /// A desktop of `session_type` on `display`, whatever the environment of
    /// the machine the test runs on says.
    fn desktop(session_type: &'static str, display: String) -> Display {
        Display {
            var: Box::new(move |name| match name {
                "DISPLAY" => Some(display.clone()),
                "XDG_SESSION_TYPE" => Some(session_type.into()),
                _ => None,
            }),
            server: Server::ours(),
        }
    }

    /// The same display, as a root daemon's.
    fn of_a_root_daemon(display: Display) -> Display {
        let server = Server {
            own: 0,
            ..display.server
        };
        Display { server, ..display }
    }

    /// The X display `:number` over TCP alone: a listener on its port that
    /// never answers, and counts who connects.
    struct Tcp {
        number: u16,
        made: Arc<AtomicUsize>,
    }

    impl Tcp {
        fn new() -> Self {
            // Below every [`Socket`]'s number, and below the ports a client
            // is given.
            let (number, v4) = (12_000..19_000)
                .find_map(|number| {
                    let port = (Ipv4Addr::LOCALHOST, 6000 + number);
                    Some((number, TcpListener::bind(port).ok()?))
                })
                .expect("a free port");
            let made = Arc::new(AtomicUsize::new(0));
            // `localhost` may name either address, and a client tries both.
            let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 6000 + number)).ok();
            for listener in [Some(v4), v6].into_iter().flatten() {
                let made = made.clone();
                std::thread::spawn(move || {
                    let mut held = Vec::new();
                    for client in listener.incoming() {
                        made.fetch_add(1, SeqCst);
                        held.push(client);
                    }
                });
            }
            Self { number, made }
        }
    }

    /// What `f` logs on this thread, with what it returned.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone()).finish();
        let out = roomler_log_capture::with_default(subscriber, f);
        (out, log.text())
    }

    /// What opening `display` comes to, and what it logs. On a thread with a
    /// limit: a connect to a server that never answers does not come back.
    fn opened(display: Display) -> (Result<(RustConnection, usize), String>, String) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(logged(|| display.open())));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("it does not come back")
    }

    /// A server of another number than this daemon's and root's.
    fn another_number() -> Server {
        Server {
            uid: |_| Ok(4321),
            own: 1000,
            outside: no_namespace(),
            logind: Logind::none(),
        }
    }

    /// A person's daemon on a server that root runs, with this logind.
    fn roots(logind: Logind) -> Server {
        Server {
            uid: |_| Ok(0),
            logind,
            ..another_number()
        }
    }

    /// A person's daemon on a server of their own account, with this logind.
    fn own_server(logind: Logind) -> Server {
        Server {
            uid: |_| Ok(1000),
            ..roots(logind)
        }
    }

    /// The one session of that person: an active X11 one on `:number`.
    fn session_on(number: u32) -> Logind {
        Logind::with(&[(1000, "x11", "active", format!(":{number}").as_str())]).0
    }

    /// A daemon in no user namespace of its own, which asks nothing outside.
    fn no_namespace() -> Outside {
        Outside {
            overflow_uid: 65534,
            uid_map: ALL.into(),
            systemd_run: "/nowhere/systemd-run".into(),
            exe: "/nowhere/roomlerd".into(),
        }
    }

    /// A person's daemon in a user namespace that maps that person alone, a
    /// server that has no number there, `run` for what is asked outside, and
    /// the person's session on `:0`.
    fn without_a_number(run: &StandIn) -> Server {
        Server {
            uid: |_| Ok(65534),
            own: 1000,
            outside: run.outside(),
            logind: session_on(0),
        }
    }

    fn lanes_display() -> String {
        std::env::var("DISPLAY").expect("the lane's DISPLAY")
    }

    /// The lane's X server's socket, by its display's number.
    fn lanes_socket() -> String {
        let display = lanes_display();
        let number = crate::xwayland::display_number(&display).expect("a local display");
        format!("/tmp/.X11-unix/X{number}")
    }

    /// Clients that come through a [`Socket`] carry no cookie of the lane's
    /// server: it takes them while this stands.
    struct Admitted(Onlooker);

    impl Admitted {
        fn new() -> Self {
            let us = Onlooker::new();
            us.0.set_access_control(AccessControl::DISABLE)
                .unwrap()
                .check()
                .expect("the lane's server lets this host's clients in");
            Self(us)
        }
    }

    impl Drop for Admitted {
        fn drop(&mut self) {
            if let Ok(asked) = self.0.0.set_access_control(AccessControl::ENABLE) {
                let _ = asked.check();
            }
        }
    }

    /// `Inner::on`, on a thread of its own: `None` when it does not come back,
    /// as a daemon whose start connects to a server that hangs does not.
    fn started(display: Display, per_question: bool) -> Option<Inner> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (clicks, _) = tokio::sync::mpsc::channel(4);
            let _ = tx.send(Inner::on(display, per_question, clicks));
        });
        rx.recv_timeout(Duration::from_secs(5)).ok()?.ok()
    }

    /// FR-93 P6a — against a REAL X server: a prompt that is answered or
    /// dismissed leaves the screen. Its unmap was never flushed, so on the
    /// FR-93 lab's GNOME 50 the panel stayed up, frozen, after the person at
    /// the screen had approved. #2029 — the panel that opens for a question,
    /// and with its kill switch set, the behaviour before this change.
    #[test]
    fn a_dismissed_prompt_leaves_the_screen() {
        if !on_the_x11_lane() {
            return;
        }
        let onlooker = Onlooker::new();
        for per_question in [true, false] {
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let panel = Inner::on(desktop("x11", lanes_display()), per_question, tx)
                .expect("the panel opens on the lane's X server");
            assert_eq!(ask(&panel, question("6acf953f1b6883945abe0e3e")), Ok(()));
            // #2029 — opened for the question, its `Ok` says so already.
            assert!(
                onlooker.sees_the_panel() || (!per_question && soon(|| onlooker.sees_the_panel())),
                "the prompt never appeared"
            );
            // #4164 — a second question while it is up: busy, never no panel.
            assert_eq!(
                ask(&panel, question("6acf953f1b6883945abe0e3f")),
                Err(crate::indicator::NotShown::Busy)
            );
            panel.dismiss("6acf953f1b6883945abe0e3e");
            assert!(
                soon(|| !onlooker.sees_the_panel()),
                "the prompt stayed on screen after it was dismissed"
            );
        }
        println!("x11-real: a dismissed prompt left the screen");
    }

    /// #2029 — a click on the real panel, by a pointer the X server moves and
    /// presses (XTest): Approve is a yes and Deny a no, said once however often
    /// it is clicked, and a click between the two says nothing and leaves the
    /// question up. For the panel a question opens, and with its kill switch set
    /// (the behaviour before this change), at its own size and at a HiDPI
    /// desktop's.
    ///
    /// Compiled with the injector that clicks, as the X11 lane builds it.
    #[cfg(feature = "enigo-input")]
    #[test]
    fn a_click_on_the_real_panel_says_what_its_button_says() {
        use super::{approve_rect, deny_rect};
        use enigo::{Button, Coordinate, Direction, Enigo, Mouse, Settings};
        const SCALE: &str = "ROOMLERD_CONSENT_PANEL_SCALE";
        if !on_the_x11_lane() {
            return;
        }
        let onlooker = Onlooker::new();
        let mut pointer =
            Enigo::new(&Settings::default()).expect("a pointer on the lane's display");
        let middle = |(x, y, w, h): (i16, i16, u16, u16)| (x + w as i16 / 2, y + h as i16 / 2);
        let (deny, approve) = (middle(deny_rect()), middle(approve_rect()));
        let between = ((deny.0 + approve.0) / 2, deny.1);
        for (per_question, k) in [(true, 1u16), (true, 2), (false, 1), (false, 2)] {
            // SAFETY (edition 2024): the lane runs its tests one at a time.
            unsafe { std::env::set_var(SCALE, k.to_string()) };
            let (tx, mut said) = tokio::sync::mpsc::channel(4);
            let panel = Inner::on(desktop("x11", lanes_display()), per_question, tx)
                .expect("the panel opens on the lane's X server");
            for (id, button, allow) in [("a", approve, true), ("d", deny, false)] {
                let how = format!("{id}, per question: {per_question}, {k}x");
                assert_eq!(ask(&panel, question(id)), Ok(()), "{how}");
                assert!(soon(|| onlooker.panel(k).is_some()), "{how}: not up");
                let (left, top) = onlooker.panel(k).unwrap();
                let mut click = |(x, y): (i16, i16)| {
                    let on_the_screen =
                        |edge: i16, at: i16| i32::from(edge) + i32::from(at) * i32::from(k);
                    let (x, y) = (on_the_screen(left, x), on_the_screen(top, y));
                    pointer.move_mouse(x, y, Coordinate::Abs).unwrap();
                    pointer.button(Button::Left, Direction::Click).unwrap();
                };
                click(between);
                std::thread::sleep(Duration::from_millis(300));
                assert_eq!(said.try_recv().ok(), None, "{how}: beside the buttons");
                assert!(onlooker.panel(k).is_some(), "{how}: it went with no answer");
                click(button);
                click(button);
                assert!(soon(|| onlooker.panel(k).is_none()), "{how}: still up");
                std::thread::sleep(Duration::from_millis(200));
                assert_eq!(said.try_recv().ok(), Some((id.into(), allow)), "{how}");
                assert_eq!(said.try_recv().ok(), None, "{how}: said twice");
            }
            // SAFETY: as above.
            unsafe { std::env::remove_var(SCALE) };
        }
        println!("x11-real: a click on the panel said what its button says");
    }

    /// #2029 — against a real X server, by its connections: the daemon's start
    /// makes none, a question makes one, and it closes with the question.
    #[test]
    fn a_start_connects_to_nothing_and_the_connection_ends_with_the_question() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let socket = Socket::new(Behind::TheLane);
        let panel = started(socket.display("x11"), true).expect("the panel starts");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(socket.count(), (0, 0), "the start connected");
        for (id, made) in [("a", 1), ("b", 2)] {
            assert_eq!(ask(&panel, question(id)), Ok(()));
            assert!(admitted.0.sees_the_panel(), "{id}: Ok is on the screen");
            assert_eq!(socket.count(), (made, 1), "{id}");
            panel.dismiss(id);
            assert!(
                soon(|| socket.count() == (made, 0)),
                "{id}: its connection outlived it: {:?}",
                socket.count()
            );
            assert!(!admitted.0.sees_the_panel());
        }
        println!(
            "x11-real: a start connected to nothing, and each question's connection ended with it"
        );
    }

    /// #2029 — the kill switch is the behaviour before this change: the panel
    /// connects when the daemon starts, and holds that one connection through
    /// every question and between them.
    #[test]
    fn the_kill_switch_gives_back_the_connection_at_the_start() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let socket = Socket::new(Behind::TheLane);
        // A daemon's start on this socket's display, its switch as `set`. Its
        // connect at the start asks nothing about the session.
        let start = |set: Option<&str>| {
            let was = std::env::var("DISPLAY").ok();
            let of = |name: &str, value: Option<&str>| match value {
                // SAFETY (edition 2024): the lane runs its tests one at a time.
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            };
            of("DISPLAY", Some(&format!(":{}", socket.number)));
            of("ROOMLERD_CONSENT_PANEL_PER_QUESTION", set);
            let panel = Inner::new(tokio::sync::mpsc::channel(4).0).expect("the panel starts");
            of("ROOMLERD_CONSENT_PANEL_PER_QUESTION", None);
            of("DISPLAY", was.as_deref());
            panel
        };
        let _unset = start(None);
        assert_eq!(socket.count(), (0, 0), "unset, a start connects to nothing");
        let panel = start(Some("0"));
        assert_eq!(socket.count(), (1, 1), "the start connects");
        for id in ["a", "b"] {
            assert_eq!(ask(&panel, question(id)), Ok(()));
            assert!(soon(|| admitted.0.sees_the_panel()), "{id}");
            panel.dismiss(id);
            assert!(soon(|| !admitted.0.sees_the_panel()), "{id}");
            assert_eq!(socket.count(), (1, 1), "{id}: the one connection stands");
        }
        println!("x11-real: the kill switch gave back the connection at the start");
    }

    /// #2029 — a Wayland session whose display no Xwayland serves: the lane's
    /// Xvfb is an X server and no Xwayland, so a question makes no connection
    /// to it. The same display on X11 takes the panel.
    #[test]
    fn a_wayland_question_connects_to_no_display_an_xwayland_does_not_serve() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        for (session_type, answer, made) in [
            ("wayland", Err(crate::indicator::NotShown::NoPanel), 0),
            ("x11", Ok(()), 1),
        ] {
            let socket = Socket::new(Behind::TheLane);
            let panel = started(socket.display(session_type), true).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), answer, "{session_type}");
            assert_eq!(socket.count().0, made, "{session_type}");
            assert_eq!(
                admitted.0.sees_the_panel(),
                answer.is_ok(),
                "{session_type}"
            );
            panel.dismiss("a");
            assert!(soon(|| !admitted.0.sees_the_panel()));
        }
        println!("x11-real: a Wayland question left a display with no Xwayland alone");
    }

    /// #2029 — a panel is up once the X server says that its window is on the
    /// screen, not once it was asked for: where the server never puts it there,
    /// the question has no panel and goes to the next surface, and the log
    /// never says that one showed it.
    #[test]
    fn a_panel_the_x_server_never_put_up_is_not_said_to_be_up() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let socket = Socket::new(Behind::TheLaneWithoutMaps);
        let panel = started(socket.display("x11"), true).expect("the panel starts");
        assert_eq!(
            ask(&panel, question("a")),
            Err(crate::indicator::NotShown::NoPanel)
        );
        assert!(!admitted.0.sees_the_panel());
        assert!(soon(|| socket.count() == (1, 0)), "its connection stands");
        println!("x11-real: a panel the X server never put up was not said to be up");
    }

    /// #2029 — the panel uses its display's local socket, and nothing else: a
    /// display that only a TCP port answers, by its number or by a host's
    /// name, and one that nothing answers, are refused at once and never
    /// connected to. The same for the kill switch's connect at the start.
    #[test]
    fn a_display_with_no_local_socket_is_refused_at_once() {
        let tcp = Tcp::new();
        for display in [
            format!(":{}", tcp.number),
            format!("localhost:{}", tcp.number),
            // No other cell's number either.
            ":19500".to_string(),
        ] {
            let asked = Instant::now();
            let panel = started(desktop("x11", display.clone()), true).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
            let took = asked.elapsed();
            assert_eq!(tcp.made.load(SeqCst), 0, "{display}: connected over TCP");
            assert!(took < Duration::from_secs(1), "{display}: {took:?}");
            assert!(started(desktop("x11", display.clone()), false).is_none());
            assert_eq!(tcp.made.load(SeqCst), 0, "{display}: at the start");
        }
    }

    /// #2029 — the panel uses the session's own X server. With a server of
    /// another number the question goes to the next surface at once, with one
    /// warning. The same for the kill switch's connect at the start.
    #[test]
    fn a_server_of_another_number_gets_no_panel() {
        let socket = Socket::new(Behind::Nobody);
        let display = || Display {
            server: another_number(),
            ..socket.display("x11")
        };
        let asked = Instant::now();
        let panel = started(display(), true).expect("the panel starts");
        assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
        assert!(asked.elapsed() < Duration::from_secs(1), "it waited for it");
        assert!(started(display(), false).is_none(), "at the start");
        let (opened, log) = opened(display());
        assert!(opened.is_err());
        assert_eq!(log.matches("WARN").count(), 1, "{log}");
        assert!(soon(|| socket.count().1 == 0), "a connection stands");
        assert_eq!(socket.heard.load(SeqCst), 0, "the connection was used");
    }

    /// #2029 — the session's own server runs as this daemon's account, or as
    /// root with a session of that account on the display. Its account is read,
    /// and the overflow uid is no account's own. logind is asked about root's
    /// server alone.
    #[test]
    fn the_sessions_own_server_runs_as_this_account_or_as_root() {
        type Uid = fn(&UnixStream) -> std::io::Result<u32>;
        let (connection, _server) = UnixStream::pair().unwrap();
        let rows: [(&str, Uid, u32, bool, bool); 7] = [
            ("a person's own", |_| Ok(1000), 1000, true, false),
            ("root's, for a person's daemon", |_| Ok(0), 1000, true, true),
            ("root's, for a root daemon", |_| Ok(0), 0, true, true),
            ("another number", |_| Ok(1001), 1000, false, false),
            (
                "another number, for a root daemon",
                |_| Ok(1000),
                0,
                false,
                false,
            ),
            ("the overflow uid", |_| Ok(65534), 65534, false, false),
            (
                "not read",
                |_| Err(std::io::ErrorKind::Other.into()),
                0,
                false,
                false,
            ),
        ];
        for (whose, uid, own, ours, logind_is_asked) in rows {
            let (logind, asked) = Logind::with(&[(1000, "x11", "active", ":0")]);
            let server = Server {
                uid,
                own,
                outside: no_namespace(),
                logind,
            };
            let is_ours = server.is_ours(&connection, ":0", Instant::now() + WITHIN);
            assert_eq!(is_ours.is_ok(), ours, "{whose}: {is_ours:?}");
            assert_eq!(asked.load(SeqCst) > 0, logind_is_asked, "{whose}");
        }
    }

    /// #2029 — a server that runs as this daemon's account needs no logind: it
    /// is the session's own on a host that has none, too.
    #[test]
    fn this_accounts_own_server_needs_no_logind() {
        let (connection, _server) = UnixStream::pair().unwrap();
        let server = |uid: fn(&UnixStream) -> std::io::Result<u32>| Server {
            uid,
            ..roots(Logind::none())
        };
        let by = Instant::now() + WITHIN;
        assert_eq!(server(|_| Ok(1000)).is_ours(&connection, ":0", by), Ok(()));
        match server(|_| Ok(0)).is_ours(&connection, ":0", by) {
            Err(NotOurs::NotKnown(why)) if why.contains("loginctl is not installed") => {}
            other => panic!("root's: {other:?}"),
        }
    }

    /// #5299 — a server of this daemon's own account whose person is not at the
    /// screen: the login screen, or another person's desktop, is in front of it.
    /// Its question goes to the next surface at once, the log says why, and it is
    /// no warning.
    ///
    /// Red before #5299: the panel went up on it, and nobody saw it. (Here the
    /// server never answers, so the question waited for it.)
    #[test]
    fn a_question_behind_another_session_gets_no_panel() {
        let socket = Socket::new(Behind::Nobody);
        let on = format!(":{}", socket.number);
        for (state, on) in [("online", &*on), ("online", ""), ("closing", &*on)] {
            let display = || Display {
                server: own_server(Logind::with(&[(1000, "x11", state, on)]).0),
                ..socket.display("x11")
            };
            let asked = Instant::now();
            let (opened, log) = opened(display());
            let why = opened.map(|_| ()).unwrap_err();
            assert!(why.contains("is not at the screen"), "{state}: {why}");
            assert_eq!(log.matches("WARN").count(), 0, "{state}: {log}");
            let panel = started(display(), true).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
            assert!(asked.elapsed() < WITHIN, "{state}: it waited for it");
        }
        assert!(soon(|| socket.count().1 == 0), "a connection stands");
        assert_eq!(socket.heard.load(SeqCst), 0, "a connection was used");
    }

    /// #5299 — against a real X server: a person's own daemon shows its panel
    /// where their session is in front, and where logind does not say, as before.
    /// Behind another session it shows none.
    #[test]
    fn the_real_panel_is_shown_where_its_session_is_in_front_or_not_known() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let of = |state: &str, number: u32| {
            Logind::with(&[(1000, "x11", state, format!(":{number}").as_str())]).0
        };
        type Knows<'a> = &'a dyn Fn(u32) -> Logind;
        let rows: [(&str, Knows<'_>, Result<(), NotShown>); 4] = [
            ("in front", &|number| of("active", number), Ok(())),
            (
                "behind",
                &|number| of("online", number),
                Err(NotShown::NoPanel),
            ),
            ("no session", &|_| Logind::with(&[]).0, Ok(())),
            ("no logind", &|_| Logind::none(), Ok(())),
        ];
        for (what, logind, answer) in rows {
            let socket = Socket::new(Behind::TheLane);
            let display = Display {
                server: own_server(logind(socket.number)),
                ..socket.display("x11")
            };
            let panel = started(display, true).expect("the panel starts");
            let up = answer.is_ok();
            assert_eq!(ask(&panel, question("a")), answer, "{what}");
            assert_eq!(admitted.0.sees_the_panel(), up, "{what}");
            panel.dismiss("a");
            assert!(soon(|| !admitted.0.sees_the_panel()), "{what}");
        }
        println!("x11-real: a panel behind another session was not shown");
    }

    /// #5299 — on Wayland it is the account's Wayland session that is asked
    /// about, and a root daemon's server has an active session already. A logind
    /// that hangs costs a question [`FRONT_WITHIN`], and it is shown as before.
    #[test]
    fn a_session_is_in_front_unless_logind_says_that_it_is_not() {
        let in_front = |server: Server, wayland: bool| {
            server.is_in_front(":0", wayland, Instant::now() + WITHIN)
        };
        let with = |kind: &str, state: &str| Logind::with(&[(1000, kind, state, "")]).0;
        for (state, said) in [("active", Ok(())), ("online", Err(NotOurs::Behind))] {
            assert_eq!(in_front(own_server(with("wayland", state)), true), said);
            assert_eq!(in_front(own_server(with("wayland", state)), false), Ok(()));
        }
        let roots = Server {
            own: 0,
            ..own_server(with("x11", "online"))
        };
        assert_eq!(in_front(roots, false), Ok(()), "a root daemon");
        let hangs = Logind::that(|_| {
            std::thread::sleep(Duration::from_secs(60));
            anyhow::bail!("nobody waits for it")
        });
        let asked = Instant::now();
        assert_eq!(in_front(own_server(hangs), false), Ok(()));
        let took = asked.elapsed();
        assert!(took >= FRONT_WITHIN - Duration::from_millis(20), "{took:?}");
        assert!(took < FRONT_WITHIN + Duration::from_millis(400), "{took:?}");
        let panels = crate::indicator::x11_ask::UP_WITHIN;
        assert!(FRONT_WITHIN * 4 <= panels, "the connect keeps its time");
    }

    /// #2029 — root's server is the session's own where logind names an active
    /// X11 session of this account on that very display, whether root has a
    /// number here or is known from outside.
    #[test]
    fn a_server_that_root_runs_needs_a_session_on_its_display() {
        let (connection, _server) = UnixStream::pair().unwrap();
        let rows: [(&str, &[Session<'_>], Result<(), NotOurs>); 7] = [
            ("this account's", &[(1000, "x11", "active", ":0")], Ok(())),
            ("none", &[], Err(NotOurs::NoSession)),
            (
                "another number's",
                &[(1001, "x11", "active", ":0")],
                Err(NotOurs::NoSession),
            ),
            (
                "another number's, and this account's elsewhere",
                &[(1001, "x11", "active", ":0"), (1000, "x11", "active", ":1")],
                Err(NotOurs::NoSession),
            ),
            (
                "not on the screen",
                &[(1000, "x11", "online", ":0")],
                Err(NotOurs::NoSession),
            ),
            (
                "closing",
                &[(1000, "x11", "closing", ":0")],
                Err(NotOurs::NoSession),
            ),
            (
                "of another type",
                &[(1000, "wayland", "active", ":0")],
                Err(NotOurs::NoSession),
            ),
        ];
        let run = StandIn::new("session", "echo 0");
        for (whose, sessions, ours) in rows {
            let logind = || Logind::with(sessions).0;
            let from_outside = Server {
                logind: logind(),
                ..without_a_number(&run)
            };
            for (known, server) in [("here", roots(logind())), ("outside", from_outside)] {
                let is_ours = server.is_ours(&connection, ":0", Instant::now() + WITHIN);
                assert_eq!(is_ours, ours, "{whose}, root known {known}");
            }
        }
    }

    /// #2029 — for a root daemon, root's server is the session's own where
    /// logind names an active X11 session on that very display, whoever's it is:
    /// its question is for whoever is at the screen. Without one, or without
    /// logind's answer, the question goes to the next surface.
    #[test]
    fn a_root_daemon_takes_roots_server_with_a_session_on_its_display() {
        let (connection, _server) = UnixStream::pair().unwrap();
        let rows: [(&str, &[Session<'_>], Result<(), NotOurs>); 7] = [
            ("a person's", &[(1000, "x11", "active", ":0")], Ok(())),
            ("a login screen's", &[(111, "x11", "active", ":0")], Ok(())),
            ("root's", &[(0, "x11", "active", ":0")], Ok(())),
            ("none", &[], Err(NotOurs::NoSession)),
            (
                "on another display",
                &[(1000, "x11", "active", ":1")],
                Err(NotOurs::NoSession),
            ),
            (
                "not on the screen",
                &[(1000, "x11", "online", ":0")],
                Err(NotOurs::NoSession),
            ),
            (
                "of another type",
                &[(1000, "wayland", "active", ":0")],
                Err(NotOurs::NoSession),
            ),
        ];
        let root_daemon = |logind| Server {
            own: 0,
            ..roots(logind)
        };
        let by = || Instant::now() + WITHIN;
        for (whose, sessions, ours) in rows {
            let server = root_daemon(Logind::with(sessions).0);
            assert_eq!(server.is_ours(&connection, ":0", by()), ours, "{whose}");
        }
        match root_daemon(Logind::none()).is_ours(&connection, ":0", by()) {
            Err(NotOurs::NotKnown(why)) if why.contains("loginctl is not installed") => {}
            other => panic!("no logind: {other:?}"),
        }
        let socket = Socket::new(Behind::Nobody);
        let (opened, log) = opened(Display {
            server: root_daemon(session_on(socket.number + 1)),
            ..socket.display("x11")
        });
        let why = opened.map(|_| ()).unwrap_err();
        assert!(why.contains("names no active X11 session on it"), "{why}");
        assert_eq!(log.matches("WARN").count(), 0, "{log}");
    }

    /// #2029 — with a server that root runs and no session on its display, or
    /// no logind to say so, the question goes to the next surface at once, the
    /// log says why, and it is no warning. The same for the kill switch's
    /// connect at the start.
    #[test]
    fn a_server_that_root_runs_without_a_session_gets_no_panel() {
        let socket = Socket::new(Behind::Nobody);
        let elsewhere = || session_on(socket.number + 1);
        let rows: [(&dyn Fn() -> Logind, &str); 2] = [
            (&elsewhere, "names no active X11 session of this account"),
            (&Logind::none, "loginctl is not installed"),
        ];
        for (logind, words) in rows {
            let display = || Display {
                server: roots(logind()),
                ..socket.display("x11")
            };
            let asked = Instant::now();
            let panel = started(display(), true).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
            assert!(asked.elapsed() < WITHIN, "it waited for it");
            assert!(started(display(), false).is_none(), "at the start");
            let (opened, log) = opened(display());
            let why = opened.map(|_| ()).unwrap_err();
            assert!(why.contains(words), "{why}");
            assert_eq!(log.matches("WARN").count(), 0, "{log}");
        }
        assert!(soon(|| socket.count().1 == 0), "a connection stands");
        assert_eq!(socket.heard.load(SeqCst), 0, "a connection was used");
    }

    /// #2029 — a logind that hangs holds neither the daemon's start nor a
    /// question past the one time for all that is asked about a display, and
    /// one read stands for every question.
    #[test]
    fn a_logind_that_hangs_holds_no_start_and_no_question() {
        let socket = Socket::new(Behind::Nobody);
        let asks = Arc::new(AtomicUsize::new(0));
        let hangs = || {
            let asks = asks.clone();
            Logind::that(move |_| {
                asks.fetch_add(1, SeqCst);
                std::thread::sleep(Duration::from_secs(60));
                anyhow::bail!("nobody waits for it")
            })
        };
        let display = |server| Display {
            server,
            ..socket.display("x11")
        };
        let limit = WITHIN + Duration::from_millis(400);
        let panel = started(display(roots(hangs())), true).expect("the panel starts");
        for id in ["a", "b"] {
            let asked = Instant::now();
            let asking = panel.start(question(id));
            assert!(asked.elapsed() < Duration::from_millis(200), "{id}: held");
            let answer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(asking.answer());
            assert_eq!(answer, Err(NotShown::NoPanel), "{id}");
            assert!(asked.elapsed() < limit, "{id}: {:?}", asked.elapsed());
        }
        assert_eq!(asks.load(SeqCst), 1, "a second read beside one that hangs");
        let asked = Instant::now();
        assert!(started(display(roots(hangs())), false).is_none());
        assert!(asked.elapsed() < limit, "the start: {:?}", asked.elapsed());

        // The account read outside and the session have one time between them.
        let run = StandIn::new("then-logind", "sleep 0.7; echo 0");
        let both = Server {
            logind: hangs(),
            ..without_a_number(&run)
        };
        let asked = Instant::now();
        let (opened, log) = opened(display(both));
        assert!(asked.elapsed() < limit, "both: {:?}", asked.elapsed());
        let why = opened.map(|_| ()).unwrap_err();
        assert!(why.contains("in time"), "{why}");
        assert_eq!(log.matches("WARN").count(), 0, "{log}");
        assert!(soon(|| socket.count().1 == 0), "a connection stands");
        assert_eq!(socket.heard.load(SeqCst), 0, "a connection was used");
    }

    /// #2029 — a server whose account this process's user namespace has no
    /// number for is known from outside it: root's, with a session here, is the
    /// session's own. An account that has a number here is never asked about.
    #[test]
    fn a_server_with_no_number_here_is_known_from_outside() {
        let (connection, _server) = UnixStream::pair().unwrap();
        let by = || Instant::now() + WITHIN;
        for (script, ours) in [
            ("echo 0", Ok(())),
            ("echo 1001", Err(NotOurs::Another(1001))),
            ("echo 1000", Err(NotOurs::Another(1000))),
            ("echo 65534", Err(NotOurs::Another(65534))),
        ] {
            let run = StandIn::new("panel", script);
            let server = without_a_number(&run);
            assert_eq!(server.is_ours(&connection, ":0", by()), ours, "{script}");
        }
        for (script, words) in [
            ("exit 1", "did not start, or it failed"),
            ("exec sleep 30", "did not answer in time"),
        ] {
            let run = StandIn::new("panel", script);
            match without_a_number(&run).is_ours(&connection, ":0", by()) {
                Err(NotOurs::NotKnown(why)) if why.contains(words) => {}
                other => panic!("{script}: {other:?}"),
            }
        }
        let run = StandIn::new("panel", "echo 0");
        let known: [fn(&UnixStream) -> std::io::Result<u32>; 4] = [
            |_| Ok(1000),
            |_| Ok(0),
            |_| Ok(4321),
            |_| Err(std::io::ErrorKind::Other.into()),
        ];
        for uid in known {
            let server = Server {
                uid,
                ..without_a_number(&run)
            };
            let _ = server.is_ours(&connection, ":0", by());
        }
        assert_eq!(run.started(), 0, "one of them was asked about");
    }

    /// #2029 — what the daemon asks with is this host's own
    /// ([`Outside::ours`]).
    #[test]
    fn the_daemon_asks_outside_with_this_hosts_own() {
        assert_eq!(Display::ours().server.outside, Outside::ours());
    }

    /// #2029 — the log's warning is for a server that is known to be another.
    /// Without an answer the question's own line says why there is no panel.
    #[test]
    fn a_question_outside_with_no_answer_is_no_warning() {
        let socket = Socket::new(Behind::Nobody);
        for (script, words, warnings) in [
            ("exit 1", "did not start, or it failed", 0),
            ("exec sleep 30", "did not answer in time", 0),
            ("echo 1001", "runs as uid 1001", 1),
        ] {
            let run = StandIn::new("words", script);
            let display = Display {
                server: without_a_number(&run),
                ..socket.display("x11")
            };
            let (opened, log) = opened(display);
            let why = opened.map(|_| ()).unwrap_err();
            assert!(why.contains(words), "{script}: {why}");
            assert_eq!(log.matches("WARN").count(), warnings, "{script}: {log}");
        }
    }

    /// #2029 — the panel comes up on a real X server that is known from
    /// outside, over the connection that was asked about, however that left
    /// it: a service manager hands its unit a blocking socket.
    #[test]
    fn the_panel_uses_the_connection_that_was_asked_about() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let socket = Socket::new(Behind::TheLane);
        let run = StandIn::new(
            "connection",
            "readlink /proc/$$/fd/0 > \"$d/stdin\"; echo 0",
        );
        let display = Display {
            server: Server {
                uid: |connection| {
                    connection.set_nonblocking(false)?;
                    Ok(65534)
                },
                logind: session_on(socket.number),
                ..without_a_number(&run)
            },
            ..socket.display("x11")
        };
        let panel = started(display, true).expect("the panel starts");
        assert_eq!(ask(&panel, question("a")), Ok(()));
        assert!(admitted.0.sees_the_panel());
        assert_eq!((socket.count(), run.started()), ((1, 1), 1));
        let ours = std::fs::read_dir("/proc/self/fd").unwrap();
        let ours = ours.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok());
        let asked_about = run.wrote("stdin");
        assert!(
            ours.into_iter()
                .any(|fd| fd.as_os_str() == asked_about.trim()),
            "{asked_about:?} is not this process's"
        );
        panel.dismiss("a");
        assert!(soon(|| !admitted.0.sees_the_panel()));
        println!("x11-real: the panel used the connection that was asked about");
    }

    /// #2029 — a display's two sockets are asked about in one time between
    /// them, no longer than a question may wait for its panel.
    #[test]
    fn a_display_is_asked_about_in_one_time() {
        if !on_the_x11_lane() {
            return;
        }
        let name = Socket::new(Behind::Nobody);
        let file = Socket::file(name.number, Behind::Nobody);
        let run = StandIn::new("one-time", "exec sleep 30");
        let display = Display {
            server: without_a_number(&run),
            ..name.display("x11")
        };
        let asked = Instant::now();
        assert!(opened(display).0.is_err());
        let took = asked.elapsed();
        assert!(took < WITHIN + Duration::from_millis(500), "{took:?}");
        assert!(WITHIN < crate::indicator::x11_ask::UP_WITHIN);
        assert!(soon(|| file.count().0 == 1), "the file was not tried");
        assert_eq!(run.started(), 1, "a unit was started after its time");
    }

    /// #2029 — that account is the kernel's word for the server of the
    /// connection, never this process's own: a server of this test's, and the
    /// system bus, which root serves, where this host has one.
    #[test]
    fn the_account_of_a_server_is_read_from_its_connection() {
        let ours = Server::ours().own;
        let socket = Socket::new(Behind::Nobody);
        let name = format!("/tmp/.X11-unix/X{}", socket.number);
        let name = SocketAddr::from_abstract_name(name).unwrap();
        let connection = UnixStream::connect_addr(&name).unwrap();
        assert_eq!(server_uid(&connection).unwrap(), ours);
        // In a user namespace that does not know root, root reads as nobody.
        let root_is_known = std::fs::read_to_string("/proc/self/uid_map")
            .is_ok_and(|map| map.split_whitespace().eq(["0", "0", "4294967295"]));
        match UnixStream::connect("/run/dbus/system_bus_socket") {
            Ok(bus) if root_is_known => {
                assert_eq!(server_uid(&bus).unwrap(), 0);
                println!("x11-real: the account of a server that root runs read as root");
            }
            _ => eprintln!("no system bus here — skipping root's half"),
        }
    }

    /// #2029 — the abstract name of a display, then its file: the panel is on
    /// the first of the two whose server's number does, and where neither's does
    /// there is no panel, with one warning for the two.
    #[test]
    fn a_displays_file_is_asked_after_its_abstract_name() {
        if !on_the_x11_lane() {
            return;
        }
        let admitted = Admitted::new();
        let name = Socket::new(Behind::Nobody);
        let file = Socket::file(name.number, Behind::TheLane);
        let first_is_not = || Display {
            server: Server {
                uid: |server| {
                    let abstract_name = server.peer_addr()?.as_abstract_name().is_some();
                    Ok(if abstract_name { 4321 } else { 1000 })
                },
                ..another_number()
            },
            ..name.display("x11")
        };
        let panel = started(first_is_not(), true).expect("the panel starts");
        assert_eq!(ask(&panel, question("a")), Ok(()));
        assert!(admitted.0.sees_the_panel());
        assert_eq!(file.count(), (1, 1));
        assert!(soon(|| name.count() == (1, 0)), "the name was not asked");
        assert_eq!(name.heard.load(SeqCst), 0, "the connection was used");
        panel.dismiss("a");
        assert!(soon(|| !admitted.0.sees_the_panel()));
        let (first, log) = opened(first_is_not());
        assert!(first.is_ok(), "{first:?}");
        assert_eq!(log.matches("WARN").count(), 0, "{log}");
        drop(first);

        let neither_is = Display {
            server: another_number(),
            ..name.display("x11")
        };
        let (neither, log) = opened(neither_is);
        assert!(neither.is_err());
        assert_eq!(log.matches("WARN").count(), 1, "{log}");
        assert!(soon(|| file.count().0 == 3), "the file was not asked");
        println!("x11-real: the panel came up on the display's file");
    }

    /// #2029 — the same with nothing stood in: a second X server that is not
    /// the display's, which CI's X11 step starts and names in
    /// `ROOMLERD_TEST_X11_SECOND`.
    #[test]
    fn a_real_second_server_gets_no_panel() {
        let Ok(display) = std::env::var("ROOMLERD_TEST_X11_SECOND") else {
            eprintln!("ROOMLERD_TEST_X11_SECOND unset — skipping (the Xvfb lane sets it)");
            return;
        };
        let onlooker = Onlooker::of(Some(&display));
        let panel = started(desktop("x11", display.clone()), true).expect("the panel starts");
        assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
        assert!(!onlooker.sees_the_panel());
        assert!(started(desktop("x11", display), false).is_none());
        println!("x11-real: a second server that is not the display's got no panel");
    }

    /// #2029 — a real X server that root runs, as a display manager may run
    /// the session's, takes the panel, as the real logind says that this account
    /// has an active X11 session on it, and a root daemon's panel, as somebody
    /// has one. CI's X11 step starts both and names the display in
    /// `ROOMLERD_TEST_X11_ROOTS`.
    #[test]
    fn a_real_server_that_root_runs_takes_the_panel() {
        let Ok(display) = std::env::var("ROOMLERD_TEST_X11_ROOTS") else {
            eprintln!("ROOMLERD_TEST_X11_ROOTS unset — skipping (the Xvfb lane sets it)");
            return;
        };
        let onlooker = Onlooker::of(Some(&display));
        let ours = || desktop("x11", display.clone());
        for (daemon, per_question) in [
            (ours(), true),
            (ours(), false),
            (of_a_root_daemon(ours()), true),
        ] {
            let panel = started(daemon, per_question).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), Ok(()));
            assert!(soon(|| onlooker.sees_the_panel()));
            panel.dismiss("a");
            assert!(soon(|| !onlooker.sees_the_panel()));
        }
        println!("x11-real: a server that root runs took the panel");
    }

    /// #2029 — the same server where the real logind names no session of this
    /// account on it: one of another number, and no session at all, where a root
    /// daemon has no panel either. CI's X11 step names the displays, in this
    /// order, in `ROOMLERD_TEST_X11_NO_SESSION`.
    #[test]
    fn a_real_server_that_root_runs_without_a_session_gets_no_panel() {
        let Ok(displays) = std::env::var("ROOMLERD_TEST_X11_NO_SESSION") else {
            eprintln!("ROOMLERD_TEST_X11_NO_SESSION unset — skipping (the Xvfb lane sets it)");
            return;
        };
        let mut shown = Vec::new();
        for display in displays.split_whitespace() {
            let onlooker = Onlooker::of(Some(display));
            let desktop = || desktop("x11", display.into());
            let panel = started(desktop(), true).expect("the panel starts");
            assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
            assert!(!onlooker.sees_the_panel());
            assert!(started(desktop(), false).is_none());
            shown.push(display);
        }
        assert_eq!(shown.len(), 2, "{displays:?}");
        let of_root = of_a_root_daemon(desktop("x11", shown[1].into()));
        let panel = started(of_root, true).expect("the panel starts");
        assert_eq!(ask(&panel, question("a")), Err(NotShown::NoPanel));
        println!("x11-real: a server that root runs with no session got no panel");
    }

    /// #2029 — an X server that takes the connection and never answers it
    /// holds neither the daemon's start nor a question past its 2 s, and a
    /// second question makes no second connection to it.
    #[test]
    fn a_server_that_never_answers_holds_no_start_and_no_question() {
        let socket = Socket::new(Behind::Nobody);
        let panel = started(socket.display("x11"), true).expect("the start hung with the server");
        for (id, within) in [("a", 3), ("b", 1)] {
            let asked = Instant::now();
            assert_eq!(
                ask(&panel, question(id)),
                Err(crate::indicator::NotShown::NoPanel)
            );
            let took = asked.elapsed();
            assert!(took < Duration::from_secs(within), "{id}: {took:?}");
            assert_eq!(socket.count(), (1, 1), "{id}");
        }
    }

    /// #4164 — the X11 panel's refusal says why, read with its X thread stood
    /// in by its flag: a second question while one is up is busy, and the
    /// first stays; once the thread has ended it is no panel, even holding
    /// a question; a dismissed question frees it.
    ///
    /// Red before #4164: both refusals were `false`, and the caller read a
    /// busy panel as no panel at all.
    #[test]
    fn the_x11_panel_says_busy_for_a_second_question_and_no_panel_once_gone() {
        use super::AtStart;
        use crate::indicator::NotShown;
        use std::sync::atomic::{AtomicBool, Ordering};
        let question = |id: &str| crate::indicator::PromptView {
            session_hex: id.into(),
            title: "Command execution request".into(),
            lead: "Alice wants to run a command on this device.".into(),
            detail: "uptime".into(),
            permissions: String::new(),
            org: String::new(),
            expires_at: Instant::now() + Duration::from_secs(30),
        };
        let panel = AtStart {
            shared: Default::default(),
            alive: Arc::new(AtomicBool::new(true)),
        };
        assert_eq!(panel.prompt(question("a")), Ok(()));
        assert_eq!(
            panel.prompt(question("b")),
            Err(NotShown::Busy),
            "a second question while one is up"
        );
        assert_eq!(
            panel
                .shared
                .lock()
                .unwrap()
                .prompt
                .as_ref()
                .map(|p| p.session_hex.as_str()),
            Some("a"),
            "the first question stays"
        );
        panel.alive.store(false, Ordering::SeqCst);
        assert_eq!(
            panel.prompt(question("c")),
            Err(NotShown::NoPanel),
            "the X thread has ended, holding a question"
        );
        panel.alive.store(true, Ordering::SeqCst);
        panel.dismiss("a");
        assert_eq!(panel.prompt(question("d")), Ok(()), "free again");
    }

    // RETIRED-NAME-ANCHOR(16): the legacy env spelling under test, on purpose
    // — see the anchor on `display_is_our_own_virtual_desktop`.
    /// The FR-27 field finding, locked. `mars` and `jupiter` both carry
    /// `ROOMLER_AGENT_VIRTUAL_DESKTOP=1` in an operator-authored systemd
    /// drop-in (FR-21 P3 kept the legacy spelling working), and both reported
    /// `native=true have_surface=true` for a prompt drawn where nobody could
    /// see it. Both spellings must decline.
    ///
    /// ⚠️ Serial and self-restoring: these are process-wide env vars.
    #[test]
    fn a_virtual_desktop_host_is_not_a_consent_surface() {
        // RETIRED-NAME-ANCHOR(9): both arms of `node_env`'s chain plus the
        // retired one, so the accessor can neither silently drop a live arm nor
        // silently start honouring the dead one. The MIDDLE arm is the
        // regression this array exists to catch: the hand-rolled version this
        // replaced read only the first and last, so `ROOMLER_NODE_*` — and the
        // config fallback behind it — were invisible here while `app.rs` saw
        // them. docs/fr/FR-46
        const KEYS: [&str; 2] = ["ROOMLERD_VIRTUAL_DESKTOP", "ROOMLER_NODE_VIRTUAL_DESKTOP"];
        const RETIRED: &str = "ROOMLER_AGENT_VIRTUAL_DESKTOP";
        let saved: Vec<_> = KEYS
            .iter()
            .chain([RETIRED].iter())
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        // SAFETY (edition 2024): no other test in this crate touches these.
        unsafe {
            for k in KEYS {
                std::env::remove_var(k);
            }
            assert!(
                !display_is_our_own_virtual_desktop(),
                "unset must not suppress the panel — an ordinary Linux desktop"
            );
            for k in KEYS {
                std::env::set_var(k, "1");
                assert!(display_is_our_own_virtual_desktop(), "{k}=1 must decline");
                std::env::set_var(k, "true");
                assert!(
                    display_is_our_own_virtual_desktop(),
                    "{k}=true must decline"
                );
                std::env::set_var(k, "0");
                assert!(
                    !display_is_our_own_virtual_desktop(),
                    "{k}=0 is off, not on"
                );
                std::env::remove_var(k);
            }

            // FR-46 P2b: the retired arm must now DECLINE to suppress the
            // panel, because nothing reads it any more. Asserted rather than
            // dropped from the loop — a virtual-desktop host that stopped
            // being recognised would put a consent prompt back on a display
            // only the remote controller can see, which is the exact FR-27
            // finding this test was written for.
            std::env::set_var(RETIRED, "1");
            assert!(
                !display_is_our_own_virtual_desktop(),
                "{RETIRED}=1 must be IGNORED — it is retired, not an alias"
            );
            std::env::remove_var(RETIRED);
            for (k, v) in saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}
