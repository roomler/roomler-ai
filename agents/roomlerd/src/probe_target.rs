// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-16 L4 — `roomlerd probe-target`: input to photon on a release build.
//!
//! The bench probe (`synthetic_backend::probe`) exists only where the
//! synthetic source does, and no release profile builds that. This window
//! brings L4 to a real host. It sits flush in the primary monitor's
//! bottom-right corner, and its marker changes when **real OS input**
//! reaches it. A bench viewer (`roomler-rc-bench=target`) moves the remote
//! pointer onto one of the 16 cells across the window's pad. The agent
//! injects that move like any other, and the window reads the cell from its
//! own pointer event and paints the cell's number into the marker. The
//! viewer then times send → the first painted frame carrying that number,
//! the same way it times a bench probe. So a round trip here also counts
//! injection, the host's compositor and the capture, which the in-process
//! probe cannot.
//!
//! Layout, in physical pixels (each window is placed and painted in the
//! pixels the capture reads, whatever the desktop's scale):
//!
//! ```text
//!   ┌──────────────────── 144 px ────────────────────┐
//!   │ 1 │ 2 │ 3 │ …                          │ 16 │   │ pad: 16 cells × 9 px, 32 px high
//!   ├────────────────────────────────────────────────┤
//!   │  8 px margin · marker grid 128 × 32 · margin   │ 48 px
//!   └────────────────────────────────────────────────┘ ← the monitor's bottom-right corner
//! ```
//!
//! The marker area is exactly the region the viewer's bottom-right decoder
//! reads (`capture::bench_marker`), at native size or a 2× or 4× downscale.
//! The viewer aims at a cell's centre, `x = mon_w − 144 + (cell − 1)·9 + 4`
//! and `y = mon_h − 64`, normalised by `(w − 1)` and `(h − 1)`: the agent's
//! own mapping (`input::enigo_backend::map_normalised_to_virtual`), so the
//! move lands on that pixel exactly. `ui/src/composables/rcBench.ts` mirrors
//! [`cell_centre`] and pins the same vectors, and
//! `tests::the_viewers_mirror_carries_this_geometry` reads that file, so the
//! two cannot drift apart.
//!
//! ## One contract, three windows (FR-167 R12 part 3, N17)
//!
//! Everything a viewer depends on lives in this file and nowhere else: the
//! geometry ([`window_rect`], [`cell_at`], [`cell_centre`]), the pixels
//! ([`render`], which paints the marker through `capture::bench_marker`),
//! what a pointer move repaints ([`repaint_for`]), how long a window stays up
//! ([`close_after`]) and the line it prints ([`placement_line`]). Each
//! platform's module only makes the window, places it, keeps it on top,
//! reads its pointer and blits [`render`]'s pixels:
//!
//! | OS | Module | Window | Pointer | On top |
//! |---|---|---|---|---|
//! | Windows | `win` | a `WS_POPUP` with `WS_EX_TOPMOST`, per-monitor DPI aware | `WM_MOUSEMOVE` | re-asserted every 500 ms (the taskbar is topmost too) |
//! | macOS | `mac` (`viewer-indicator-macos`) | a non-activating `NSPanel` that becomes key (and takes key back, [`KeyWatch`]), at the screen-saver level, sized in points so its backing holds exactly 144 × 80 pixels; refused outside the person's GUI session ([`NO_GUI_SESSION_REFUSAL`]) | `mouseMoved:` through an always-active tracking area | its level is above the Dock and the menu bar |
//! | Linux, X11 | `x11` (`scrap-capture`) | an override-redirect window on the RandR primary monitor, the one the X11 capture reads | `MotionNotify` | restacked above every 500 ms |
//! | Linux, Wayland | none: [`linux_session_refusal`] | — | — | — |
//!
//! ⚠️ **Wayland has no way to place the window.** A Wayland client cannot
//! choose its position or stay above other windows, and an Xwayland window is
//! placed and stacked by the compositor, so the marker would not land in the
//! corner the viewer reads. On a Wayland session `probe-target` refuses with
//! that reason, before it opens anything, rather than open a window in the
//! wrong place and let a run time nothing. A shell that reaches Xwayland
//! through a bare `DISPLAY` (an ssh shell with `DISPLAY=:0`, `sudo -u`, a user
//! unit) carries no Wayland variable, so the X server itself is asked as well
//! ([`XWAYLAND_REFUSAL`]), and a display no local socket reaches (`ssh -X`)
//! is refused too ([`NO_LOCAL_X_REFUSAL`]).
//!
//! ⚠️ **A bench tool, run on purpose.** It covers the corner of the screen
//! (on Windows, the clock in the taskbar), it holds the remote pointer in its
//! pad while probing, and it closes on its own after `--seconds` (default
//! 600, at most a day), or on a right-click. It has no input of its own beyond
//! reading the pointer over its pad: no hook, no key reading (FR-92). Nothing
//! starts it but a person typing `roomlerd probe-target` in their session.

use std::time::Duration;

use crate::capture::bench_marker;

/// The window's width: the marker's margin, grid and margin.
pub const WIDTH: u32 = bench_marker::MARGIN * 2 + bench_marker::W;
/// The marker area's height, at the bottom of the window.
pub const MARKER_H: u32 = bench_marker::MARGIN * 2 + bench_marker::H;
/// The pad's height, above the marker.
pub const PAD_H: u32 = 32;
pub const HEIGHT: u32 = PAD_H + MARKER_H;
/// Cells across the pad, numbered 1..=CELLS.
pub const CELLS: u16 = 16;
pub const CELL_W: u32 = WIDTH / CELLS as u32;
/// The longest a window stays up, whatever `--seconds` asks: a bench window
/// is never left on a host for more than a day.
pub const MAX_SECONDS: u64 = 24 * 3600;

/// The window's rectangle `(x, y, w, h)`: flush with the bottom-right corner
/// of a monitor at `(left, top)` sized `mon_w × mon_h`.
pub fn window_rect(left: i32, top: i32, mon_w: u32, mon_h: u32) -> (i32, i32, u32, u32) {
    (
        left + mon_w as i32 - WIDTH as i32,
        top + mon_h as i32 - HEIGHT as i32,
        WIDTH,
        HEIGHT,
    )
}

/// The cell under a window-relative point: 1..=CELLS inside the pad, else
/// `None` (the marker area, or outside the window).
pub fn cell_at(x: i32, y: i32) -> Option<u16> {
    if x < 0 || y < 0 || y >= PAD_H as i32 || x >= (CELL_W * CELLS as u32) as i32 {
        return None;
    }
    Some((x as u32 / CELL_W) as u16 + 1)
}

/// A cell's centre in a `mon_w × mon_h` monitor's own pixels, the point a
/// viewer aims at. `None` for a cell outside 1..=CELLS or a monitor too
/// small to hold the window.
pub fn cell_centre(mon_w: u32, mon_h: u32, cell: u16) -> Option<(u32, u32)> {
    if !(1..=CELLS).contains(&cell) || mon_w < WIDTH || mon_h < HEIGHT {
        return None;
    }
    let x = mon_w - WIDTH + (u32::from(cell) - 1) * CELL_W + CELL_W / 2;
    let y = mon_h - HEIGHT + PAD_H / 2;
    Some((x, y))
}

/// What a pointer move to the window-relative pixel `(x, y)` repaints: the
/// cell's number when the move reached a cell other than the one the marker
/// shows (`painted`), else `None` (the marker area, outside the window, or
/// the cell already shown). Every platform's window reads its pointer
/// through this, so a cell means the same pixels on each.
pub fn repaint_for(painted: Option<u16>, x: i32, y: i32) -> Option<u16> {
    let cell = cell_at(x, y)?;
    (painted != Some(cell)).then_some(cell)
}

/// How long a window stays up for `--seconds`: at least a second, at most
/// [`MAX_SECONDS`].
pub fn close_after(seconds: u64) -> Duration {
    Duration::from_secs(seconds.clamp(1, MAX_SECONDS))
}

/// The line a window prints once it is up: where it sits, on what, and when
/// it closes. Every platform prints the same words, so a run's log reads the
/// same on each.
pub fn placement_line(
    rect: (i32, i32, u32, u32),
    mon: (u32, u32),
    on: &str,
    seconds: u64,
) -> String {
    let (x, y, w, h) = rect;
    let (mon_w, mon_h) = mon;
    format!(
        "probe-target: {w}x{h} at ({x},{y}) on a {mon_w}x{mon_h} {on}; {CELLS} cells; \
         closes after {} s or on a right-click",
        close_after(seconds).as_secs()
    )
}

/// The window's pixels, BGRA, top-down, `WIDTH × HEIGHT`. The pad's cells
/// alternate two dark greys so a person can see them; the marker area
/// carries `value`, or stays plain mid-grey before the first move, which the
/// decoder reads as nothing (every block sits in its dead band).
pub fn render(value: Option<u16>) -> Vec<u8> {
    let stride = WIDTH * 4;
    let mut px = vec![0u8; (stride * HEIGHT) as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let v: u8 = if y < PAD_H {
                if (x / CELL_W).is_multiple_of(2) {
                    0x30
                } else {
                    0x50
                }
            } else {
                0x80
            };
            let i = (y * stride + x * 4) as usize;
            px[i..i + 4].copy_from_slice(&[v, v, v, 0xFF]);
        }
    }
    if let Some(value) = value {
        // A canvas exactly the window's size: the bottom-left grid of a
        // 144-wide canvas sits MARGIN in from both edges, which is where a
        // frame's bottom-right decoder looks once the window is flush in the
        // monitor's corner.
        bench_marker::paint_bgra(&mut px, WIDTH, HEIGHT, stride, value);
    }
    px
}

/// The side of the cursor a window may show over its pad, in pixels.
pub const CURSOR_W: u32 = 32;
/// That cursor's hotspot: its centre, so the image reaches at most 16 px
/// above and below the point the viewer aims at.
pub const CURSOR_HOT: (u32, u32) = (16, 16);

/// The cursor a window shows over its pad where the capture draws the
/// pointer into its frames (a Mac: `kCGDisplayStreamShowCursor`), BGRA,
/// top-down, `CURSOR_W × CURSOR_W`, its hotspot at [`CURSOR_HOT`]: a black
/// cross with a white edge, opaque only within 11 px of the hotspot. The
/// system arrow hangs about 46 px below its tip on a 2× screen, and parked on
/// the pad's middle row it would cover the marker's top blocks and margin, so
/// no probe would read. Centred on the pad's middle row this one stays inside
/// the pad (`the_pad_cursor_never_reaches_the_marker`).
pub fn pad_cursor() -> Vec<u8> {
    let (hx, hy) = (CURSOR_HOT.0 as i32, CURSOR_HOT.1 as i32);
    // The cross: two 2-px bars, 21 px long, through the hotspot's pixels.
    let core = |x: i32, y: i32| {
        let along = |v: i32, h: i32| (h - 10..=h + 10).contains(&v);
        let across = |v: i32, h: i32| (h - 1..=h).contains(&v);
        (across(y, hy) && along(x, hx)) || (across(x, hx) && along(y, hy))
    };
    let mut px = vec![0u8; (CURSOR_W * CURSOR_W * 4) as usize];
    for y in 0..CURSOR_W as i32 {
        for x in 0..CURSOR_W as i32 {
            let edge = (-1..=1).any(|dy| (-1..=1).any(|dx| core(x + dx, y + dy)));
            let bgra = if core(x, y) {
                [0x00, 0x00, 0x00, 0xFF]
            } else if edge {
                [0xFF, 0xFF, 0xFF, 0xFF]
            } else {
                [0, 0, 0, 0]
            };
            let i = ((y as u32 * CURSOR_W + x as u32) * 4) as usize;
            px[i..i + 4].copy_from_slice(&bgra);
        }
    }
    px
}

/// N5 — a cell's cursor carries its number in a grid of `CURSOR_GRID ×
/// CURSOR_GRID` blocks, the 16 bits of `bench_marker::word(cell)` (the cell
/// and its CRC-4), most significant first, row by row: black is 1, white 0.
pub const CURSOR_GRID: u32 = 4;
/// One block's side in a cell's cursor, in pixels.
pub const CURSOR_BLOCK: u32 = CURSOR_W / CURSOR_GRID;

/// FR-167 R12 part 3, N5 — the cursor a window shows while the pointer is in
/// `cell`, BGRA, top-down, `CURSOR_W × CURSOR_W`, every pixel opaque, its
/// hotspot at [`CURSOR_HOT`]. A move onto another cell changes the cursor as
/// it changes the marker, and the host's cursor channel sends the new image
/// (`cursor:shape`, `capture::cursor`), so a viewer that reads the cell back
/// out of it ([`cursor_cell`], mirrored by `probeCursorCell` in
/// `ui/src/composables/rcBench.ts`) times move sent → cursor message
/// received: the cursor's own path, beside the picture's. Opaque all over, so
/// no capture crops it (`x11_cursor::shape_of` drops a transparent border).
pub fn cell_cursor(cell: u16) -> Vec<u8> {
    let word = bench_marker::word(cell);
    let mut px = vec![0u8; (CURSOR_W * CURSOR_W * 4) as usize];
    for y in 0..CURSOR_W {
        for x in 0..CURSOR_W {
            let bit = (y / CURSOR_BLOCK) * CURSOR_GRID + x / CURSOR_BLOCK;
            let v = if (word >> (15 - bit)) & 1 == 1 {
                0x00
            } else {
                0xFF
            };
            let i = ((y * CURSOR_W + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[v, v, v, 0xFF]);
        }
    }
    px
}

/// The cell a cursor image carries ([`cell_cursor`]), read at each block's
/// centre, or `None` for any other image: not square, a block neither clearly
/// black nor clearly white or not opaque, or a CRC that does not match. Any
/// square whose side is a multiple of the grid reads, so a cursor an OS drew
/// larger still does. BGRA, top-down, `w × h × 4` bytes.
pub fn cursor_cell(bgra: &[u8], w: u32, h: u32) -> Option<u16> {
    if w != h || w < CURSOR_GRID || !w.is_multiple_of(CURSOR_GRID) {
        return None;
    }
    let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let px = bgra.get(..len)?;
    let block = w / CURSOR_GRID;
    let mut word: u16 = 0;
    for by in 0..CURSOR_GRID {
        for bx in 0..CURSOR_GRID {
            let (x, y) = (bx * block + block / 2, by * block + block / 2);
            let i = ((y * w + x) * 4) as usize;
            let (b, g, r, a) = (
                u32::from(px[i]),
                u32::from(px[i + 1]),
                u32::from(px[i + 2]),
                px[i + 3],
            );
            if a < 0xC0 {
                return None;
            }
            let luma = (299 * r + 587 * g + 114 * b) / 1000;
            let bit = match luma {
                0..=63 => 1,
                193..=255 => 0,
                _ => return None,
            };
            word = (word << 1) | bit;
        }
    }
    let cell = word >> 4;
    ((1..=CELLS).contains(&cell) && bench_marker::word(cell) == word).then_some(cell)
}

/// The refusal a Wayland session gets (N17): said before anything opens.
pub const WAYLAND_REFUSAL: &str = "probe-target cannot run on a Wayland session: a Wayland client \
     cannot place its window or keep it above others, and an Xwayland window is placed and \
     stacked by the compositor, so the marker would not sit in the corner the viewer reads. \
     Bench this host from an X11 (Xorg) session, or with a roomlerd built with the synthetic \
     source";

/// The refusal a Linux shell with no X display gets.
pub const NO_DISPLAY_REFUSAL: &str = "probe-target needs the signed-in X11 desktop: DISPLAY is \
     not set. Run it from a terminal in that session, as the person signed in there";

/// #5015's review, m2 — the refusal an Xwayland server gets when the
/// environment did not say Wayland: a bare `DISPLAY=:0` in an ssh shell, a
/// `sudo -u` or a user unit on a Wayland desktop. Asked of the server itself,
/// as the capture asks it (`capture::x_server_is_xwayland`, FR-93).
pub const XWAYLAND_REFUSAL: &str = "probe-target cannot run on Xwayland: the X server on \
     DISPLAY says it is a Wayland compositor's Xwayland, so the window would be placed and \
     stacked by the compositor, and this host's capture does not read that X server's root. \
     Bench this host from an X11 (Xorg) session, or with a roomlerd built with the synthetic \
     source";

/// m2 — the refusal a display no local socket reaches gets: `ssh -X`'s
/// `localhost:10.0` is the viewer's own screen, never this host's, and a TCP
/// connect to a closed port can hang for a minute (`capture::x_server_query`).
pub const NO_LOCAL_X_REFUSAL: &str = "probe-target needs this host's own X server: no local \
     X server accepted this process on DISPLAY (a forwarded ssh -X display is another \
     machine's screen; or no XAUTHORITY, as under sudo -u). Run it from a terminal in the \
     signed-in X11 session, as the person signed in there";

/// Why a Linux session cannot run the window, or `None` when it can: an X11
/// session whose display is a local, real X server. Read from the session's
/// own environment (`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`), so a
/// terminal in a Wayland session refuses even though Xwayland gives it a
/// `DISPLAY`; then, only when the environment passes, `xwayland(display)`
/// asks the server itself (m2): `Some(true)` for Xwayland, `Some(false)` for
/// a real X server, `None` when no local socket reaches one. Pure but for
/// that question, so every OS's test lane reads its cases.
pub fn linux_session_refusal(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
    xwayland: impl FnOnce(&str) -> Option<bool>,
) -> Option<&'static str> {
    fn set(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let session = set(session_type).map(str::to_ascii_lowercase);
    let wayland = match session.as_deref() {
        Some("wayland") => true,
        // A session that says X11 is X11, whatever else is in the
        // environment (a nested compositor's socket, say).
        Some("x11") => false,
        // Unset, or `tty` / `unspecified` from a terminal the session
        // manager did not start: a Wayland compositor's socket decides.
        _ => set(wayland_display).is_some(),
    };
    if wayland {
        return Some(WAYLAND_REFUSAL);
    }
    let Some(display) = set(display) else {
        return Some(NO_DISPLAY_REFUSAL);
    };
    match xwayland(display) {
        Some(false) => None,
        Some(true) => Some(XWAYLAND_REFUSAL),
        None => Some(NO_LOCAL_X_REFUSAL),
    }
}

/// #5015's review, m3 — the refusal a Mac process outside the person's GUI
/// login session gets (`CGSessionCopyCurrentDictionary` answers none: a start
/// over `roomler exec`, `roomler ssh` or launchd). Said before any window is
/// made.
pub const NO_GUI_SESSION_REFUSAL: &str = "probe-target needs the signed-in Mac desktop: this \
     process is outside any GUI login session (started over roomler exec, roomler ssh or by \
     launchd), so the window server would not show its window. Run it from Terminal in that \
     session, as the person signed in there";

/// m3 — the refusal a Mac window the window server did not show gets.
pub const NOT_SHOWN_REFUSAL: &str = "probe-target: the window server did not show the window \
     (it has no window number, or it is not on screen), so a run would time nothing. Run it \
     from Terminal in the signed-in Mac session, as the person signed in there";

/// m3 — why a made Mac window cannot serve a run, or `None`: AppKit numbers
/// a window above 0 only when the window server gave it a device (the
/// session panel's test, `indicator::mac`), and a window ordered front that
/// is not visible never reached the screen.
pub fn mac_window_refusal(window_number: isize, visible: bool) -> Option<&'static str> {
    (window_number <= 0 || !visible).then_some(NOT_SHOWN_REFUSAL)
}

/// m1 — how often the Mac window looks whether it is still key, the cadence
/// at which the Windows one re-asserts topmost.
pub const KEY_LOOK_EVERY: Duration = Duration::from_millis(500);
/// m1 — looks in a row without key, a retake asked at each, before the
/// window says it cannot take key back.
pub const KEY_LOOKS_BEFORE_WARNING: u32 = 2;
/// m1 — the least time between two "took key back" lines: retakes in between
/// are counted into the next line, so a window that keeps losing key does not
/// flood the terminal.
pub const KEY_LINE_EVERY: Duration = Duration::from_secs(10);

/// #5015's review, m1 — the Mac window's watch on its key status. Only a key
/// window's cursor holds while this app is inactive, and the Mac capture
/// draws the pointer into its frames: once anything else takes key (a click
/// elsewhere, Approve on a consent panel as the viewer reconnects, a
/// notification), the system arrow is back over the marker and every probe
/// reads nothing. So the window looks every [`KEY_LOOK_EVERY`], asks for key
/// back when it lost it, and says so: one line per retake, at most one per
/// [`KEY_LINE_EVERY`], a WARNING when it cannot, and a count at the end.
///
/// #5017's review, m2: it asks for key back only while the pointer is over
/// the window ([`retake_key`]). The pad's cursor matters only there, and a
/// probe puts the pointer there; a person answering a prompt that needs key,
/// or pressing Ctrl-C in Terminal, has it elsewhere, and keeps key.
#[derive(Debug, Default)]
pub struct KeyWatch {
    retakes: u32,
    unsaid: u32,
    last_line: Option<Duration>,
    unkeyed: u32,
    warned: bool,
}

/// m2 — whether a look asks for key back: only when the window is not key
/// and the pointer is over it.
pub fn retake_key(was_key: bool, pointer_over: bool) -> bool {
    !was_key && pointer_over
}

/// m2 — whether the pointer `p` is over a window whose frame is `(x, y, w,
/// h)`, both in AppKit's screen points (origin bottom-left). The edges count
/// on both sides: AppKit's pointer y runs 1 to the screen's height, a point
/// above the pixel rows, and the window sits on the screen's bottom edge.
pub fn pointer_over(frame: (f64, f64, f64, f64), p: (f64, f64)) -> bool {
    let (x, y, w, h) = frame;
    p.0 >= x && p.0 <= x + w && p.1 >= y && p.1 <= y + h
}

impl KeyWatch {
    /// One look, `at` after the window opened: `was_key` before it, whether
    /// the pointer was over the window, and `key_now` after the retake it
    /// asked for ([`retake_key`]). The line to print, if any.
    pub fn look(
        &mut self,
        was_key: bool,
        key_now: bool,
        pointer_over: bool,
        at: Duration,
    ) -> Option<String> {
        if was_key && self.unkeyed == 0 {
            return None;
        }
        if !was_key && !key_now && !pointer_over {
            // m2 — not asked: the pointer is elsewhere, so whatever took key
            // keeps it. No retake, and no step towards the warning.
            return None;
        }
        if was_key || key_now {
            // Key again: this look's retake, or an earlier one AppKit
            // finished between two looks.
            self.unkeyed = 0;
            self.warned = false;
            self.retakes += 1;
            self.unsaid += 1;
            if self
                .last_line
                .is_some_and(|t| at.saturating_sub(t) < KEY_LINE_EVERY)
            {
                return None;
            }
            let n = std::mem::take(&mut self.unsaid);
            self.last_line = Some(at);
            let secs = at.as_secs_f64();
            return Some(if n == 1 {
                format!(
                    "probe-target: at +{secs:.1} s the window was not key and took key back: \
                     the pad shows its own cursor again"
                )
            } else {
                format!(
                    "probe-target: the window took key back {n} times up to +{secs:.1} s \
                     ({} in all): the pad shows its own cursor again",
                    self.retakes
                )
            });
        }
        self.unkeyed += 1;
        if self.unkeyed < KEY_LOOKS_BEFORE_WARNING || self.warned {
            return None;
        }
        self.warned = true;
        Some(format!(
            "probe-target: WARNING at +{:.1} s the window has lost key and cannot take it back, \
             so the system arrow may cover the marker and probes may read nothing: left-click \
             the pad once",
            at.as_secs_f64()
        ))
    }

    /// The run's last line about key, when the window ever lost it.
    pub fn closing_line(&self) -> Option<String> {
        match self.retakes {
            0 => None,
            1 => Some("probe-target: the window took key back once in this run".to_string()),
            n => Some(format!(
                "probe-target: the window took key back {n} times in this run"
            )),
        }
    }
}

/// Run the window until it closes: after `seconds`, or on a right-click.
#[cfg(windows)]
pub fn run(seconds: u64) -> anyhow::Result<()> {
    win::run(seconds)
}

/// Run the window until it closes: after `seconds`, or on a right-click.
#[cfg(all(target_os = "macos", feature = "viewer-indicator-macos"))]
pub fn run(seconds: u64) -> anyhow::Result<()> {
    mac::run(seconds)
}

/// Run the window until it closes: after `seconds`, or on a right-click.
#[cfg(all(target_os = "linux", feature = "scrap-capture"))]
pub fn run(seconds: u64) -> anyhow::Result<()> {
    let var = |k: &str| std::env::var(k).ok();
    if let Some(why) = linux_session_refusal(
        var("XDG_SESSION_TYPE").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
        var("DISPLAY").as_deref(),
        crate::capture::x_server_xwayland,
    ) {
        anyhow::bail!(why);
    }
    x11::run(seconds)
}

#[cfg(not(any(
    windows,
    all(target_os = "macos", feature = "viewer-indicator-macos"),
    all(target_os = "linux", feature = "scrap-capture")
)))]
pub fn run(_seconds: u64) -> anyhow::Result<()> {
    anyhow::bail!(
        "probe-target is not in this build: it needs Windows, macOS with the \
         `viewer-indicator-macos` feature, or Linux with `scrap-capture` (an X11 session). \
         The release builds carry each. Bench this host with a roomlerd built with the \
         synthetic source instead"
    )
}

#[cfg(windows)]
mod win;

#[cfg(all(target_os = "macos", feature = "viewer-indicator-macos"))]
mod mac;

#[cfg(all(target_os = "linux", feature = "scrap-capture"))]
mod x11;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_the_marker_plus_a_pad_flush_in_the_corner() {
        assert_eq!((WIDTH, MARKER_H, PAD_H, HEIGHT), (144, 48, 32, 80));
        assert_eq!((CELLS, CELL_W), (16, 9));
        assert_eq!(window_rect(0, 0, 1920, 1080), (1776, 1000, 144, 80));
        // A secondary monitor left of the primary: the corner moves with it.
        assert_eq!(window_rect(-2560, 0, 2560, 1440), (-144, 1360, 144, 80));
    }

    #[test]
    fn a_point_maps_to_its_cell_and_the_marker_area_to_none() {
        assert_eq!(cell_at(0, 0), Some(1));
        assert_eq!(cell_at(8, 31), Some(1));
        assert_eq!(cell_at(9, 0), Some(2));
        assert_eq!(cell_at(143, 10), Some(16));
        // The marker area and anything outside the window are not cells.
        assert_eq!(cell_at(10, 32), None);
        assert_eq!(cell_at(144, 10), None);
        assert_eq!(cell_at(-1, 10), None);
        assert_eq!(cell_at(10, -1), None);
    }

    #[test]
    fn every_cell_centre_lands_in_its_own_cell() {
        let (mon_w, mon_h) = (1920u32, 1080u32);
        let (wx, wy, _, _) = window_rect(0, 0, mon_w, mon_h);
        for cell in 1..=CELLS {
            let (x, y) = cell_centre(mon_w, mon_h, cell).expect("centre");
            assert_eq!(
                cell_at(x as i32 - wx, y as i32 - wy),
                Some(cell),
                "cell {cell}"
            );
        }
        // The vectors `rcBench.spec.ts` pins too.
        assert_eq!(cell_centre(1920, 1080, 1), Some((1780, 1016)));
        assert_eq!(cell_centre(1920, 1080, 16), Some((1915, 1016)));
        assert_eq!(cell_centre(2560, 1600, 7), Some((2474, 1536)));
        assert_eq!(cell_centre(1920, 1080, 0), None);
        assert_eq!(cell_centre(1920, 1080, 17), None);
        assert_eq!(cell_centre(100, 1080, 1), None);
    }

    /// N17 — a Mac at 2× puts the pointer in whole points, so a move lands on
    /// an even pixel, never the odd centre a viewer aims at. Every cell's
    /// centre, moved to the even pixel on either side, still lands in its own
    /// cell: a 2× desktop reads the same cells as a 1× one.
    #[test]
    fn a_centre_a_point_off_still_lands_in_its_cell() {
        for cell in 1..=CELLS {
            let x = i32::from(cell - 1) * CELL_W as i32 + (CELL_W / 2) as i32;
            for dx in [-1, 0, 1] {
                assert_eq!(
                    cell_at(x + dx, (PAD_H / 2) as i32),
                    Some(cell),
                    "cell {cell} {dx:+}"
                );
            }
        }
    }

    #[test]
    fn a_move_repaints_only_when_it_reaches_another_cell() {
        // The first move into a cell paints it.
        assert_eq!(repaint_for(None, 4, 16), Some(1));
        // A move inside the cell already shown repaints nothing.
        assert_eq!(repaint_for(Some(1), 8, 30), None);
        // The next cell repaints.
        assert_eq!(repaint_for(Some(1), 9, 0), Some(2));
        // The marker area and outside the window keep the number shown.
        assert_eq!(repaint_for(Some(2), 50, 40), None);
        assert_eq!(repaint_for(Some(2), -3, 10), None);
        assert_eq!(repaint_for(None, 200, 10), None);
    }

    #[test]
    fn a_window_stays_up_between_a_second_and_a_day() {
        assert_eq!(close_after(0), Duration::from_secs(1));
        assert_eq!(close_after(600), Duration::from_secs(600));
        assert_eq!(close_after(u64::MAX), Duration::from_secs(MAX_SECONDS));
    }

    #[test]
    fn every_window_prints_the_same_line() {
        assert_eq!(
            placement_line((1776, 1000, 144, 80), (1920, 1080), "primary monitor", 600),
            "probe-target: 144x80 at (1776,1000) on a 1920x1080 primary monitor; 16 cells; \
             closes after 600 s or on a right-click"
        );
        // The clamp shows in the line, so a typo never reads as a day-long window.
        assert!(placement_line((0, 0, 144, 80), (144, 80), "screen", 0).contains("after 1 s"));
    }

    /// N17 — on a Mac the capture draws the pointer into the frames. The
    /// cursor the window shows, its hotspot on any cell's centre, never
    /// reaches the marker area below the pad, so the marker reads with the
    /// pointer parked on the pad.
    #[test]
    fn the_pad_cursor_never_reaches_the_marker() {
        let cursor = pad_cursor();
        assert_eq!(cursor.len(), (CURSOR_W * CURSOR_W * 4) as usize);
        let opaque: Vec<(i32, i32)> = (0..CURSOR_W as i32)
            .flat_map(|y| (0..CURSOR_W as i32).map(move |x| (x, y)))
            .filter(|&(x, y)| cursor[((y as u32 * CURSOR_W + x as u32) * 4 + 3) as usize] != 0)
            .collect();
        assert!(!opaque.is_empty());
        // The hotspot itself is drawn, so a person can see where it is.
        let (hx, hy) = (CURSOR_HOT.0 as i32, CURSOR_HOT.1 as i32);
        assert!(opaque.contains(&(hx, hy)));
        // Every cell's centre sits on the pad's middle row (`cell_centre`).
        let cy = (PAD_H / 2) as i32;
        for &(x, y) in &opaque {
            let wy = cy - hy + y;
            assert!(
                wy < PAD_H as i32,
                "the cursor's pixel ({x},{y}) lands on window row {wy}, in the marker area \
                 (from row {PAD_H})"
            );
        }
        // And a screen of that cursor over a painted window still reads.
        let mut window = render(Some(9));
        let (cx, cy) = (8 * CELL_W as i32 + (CELL_W / 2) as i32, (PAD_H / 2) as i32);
        for &(x, y) in &opaque {
            let (wx, wy) = (cx - hx + x, cy - hy + y);
            if (0..WIDTH as i32).contains(&wx) && (0..HEIGHT as i32).contains(&wy) {
                let i = ((wy as u32 * WIDTH + wx as u32) * 4) as usize;
                let s = ((y as u32 * CURSOR_W + x as u32) * 4) as usize;
                window[i..i + 4].copy_from_slice(&cursor[s..s + 4]);
            }
        }
        assert_eq!(read_back(&window, 1920, 1080), Some(9));
    }

    /// N5 — each cell's cursor reads back as that cell and no other, at its
    /// own size and drawn twice as large; the number sits where the viewer's
    /// mirror looks (cell 7's word is 0x0079, MSB first, row by row); and a
    /// cursor that is not one of these reads as nothing.
    #[test]
    fn a_cells_cursor_carries_its_number() {
        for cell in 1..=CELLS {
            let px = cell_cursor(cell);
            assert_eq!(px.len(), (CURSOR_W * CURSOR_W * 4) as usize);
            assert!(
                px.chunks_exact(4).all(|p| p[3] == 0xFF),
                "cell {cell}: opaque"
            );
            assert_eq!(cursor_cell(&px, CURSOR_W, CURSOR_W), Some(cell));
            let big = CURSOR_W * 2;
            let mut doubled = vec![0u8; (big * big * 4) as usize];
            for y in 0..big {
                for x in 0..big {
                    let s = (((y / 2) * CURSOR_W + x / 2) * 4) as usize;
                    let d = ((y * big + x) * 4) as usize;
                    doubled[d..d + 4].copy_from_slice(&px[s..s + 4]);
                }
            }
            assert_eq!(
                cursor_cell(&doubled, big, big),
                Some(cell),
                "cell {cell} at 2x"
            );
        }
        assert_eq!(bench_marker::word(7), 0x0079);
        let seven = cell_cursor(7);
        let bit_at = |bx: u32, by: u32| {
            let (x, y) = (bx * CURSOR_BLOCK + 1, by * CURSOR_BLOCK + 1);
            u16::from(seven[((y * CURSOR_W + x) * 4) as usize] == 0)
        };
        let read: u16 = (0..CURSOR_GRID * CURSOR_GRID).fold(0, |w, i| {
            (w << 1) | bit_at(i % CURSOR_GRID, i / CURSOR_GRID)
        });
        assert_eq!(read, 0x0079);
        // Not a cell's cursor: the pad's cross, all white, a grey block, a
        // flipped bit (the CRC), and a cursor that is not square.
        assert_eq!(cursor_cell(&pad_cursor(), CURSOR_W, CURSOR_W), None);
        assert_eq!(
            cursor_cell(&vec![0xFF; seven.len()], CURSOR_W, CURSOR_W),
            None
        );
        let mut grey = seven.clone();
        let c = ((4 * CURSOR_W + 4) * 4) as usize;
        grey[c..c + 3].copy_from_slice(&[128, 128, 128]);
        assert_eq!(cursor_cell(&grey, CURSOR_W, CURSOR_W), None);
        let mut flipped = seven.clone();
        let c = ((28 * CURSOR_W + 28) * 4) as usize;
        let v = 0xFF - flipped[c];
        flipped[c..c + 3].copy_from_slice(&[v, v, v]);
        assert_eq!(cursor_cell(&flipped, CURSOR_W, CURSOR_W), None);
        assert_eq!(cursor_cell(&seven, CURSOR_W, CURSOR_W / 2), None);
        // A cell's cursor parked on a cell's centre stays inside the pad.
        assert!(CURSOR_HOT.1 <= PAD_H / 2 && CURSOR_W - CURSOR_HOT.1 <= PAD_H / 2);
    }

    /// N17 — a Wayland session refuses before anything opens, with the
    /// reason; an X11 session with a display runs; a shell with no display
    /// is told where to run it.
    #[test]
    fn a_wayland_session_is_refused_and_an_x11_one_runs() {
        // A real, local X server; the environment's cases never reach the
        // server's own answer unless they pass (m2 has its own test).
        let r = |s, w, d| linux_session_refusal(s, w, d, |_| Some(false));
        // GNOME or KDE on Wayland: Xwayland gives the terminal a DISPLAY, and
        // the window would still land where the compositor puts it.
        assert_eq!(
            r(Some("wayland"), Some("wayland-0"), Some(":0")),
            Some(WAYLAND_REFUSAL)
        );
        assert_eq!(r(Some("Wayland"), None, Some(":0")), Some(WAYLAND_REFUSAL));
        // No session type, a compositor's socket: Wayland.
        assert_eq!(
            r(None, Some("wayland-1"), Some(":1")),
            Some(WAYLAND_REFUSAL)
        );
        assert_eq!(
            r(Some("tty"), Some("wayland-0"), Some(":0")),
            Some(WAYLAND_REFUSAL)
        );
        // An X11 session runs, a stray Wayland socket in it included.
        assert_eq!(r(Some("x11"), None, Some(":0")), None);
        assert_eq!(r(Some("x11"), Some("wayland-0"), Some(":0")), None);
        assert_eq!(r(None, None, Some(":0")), None);
        assert_eq!(r(None, Some("  "), Some(":0")), None);
        // No display at all: a service's shell, or SSH without forwarding.
        assert_eq!(r(Some("x11"), None, None), Some(NO_DISPLAY_REFUSAL));
        assert_eq!(r(None, None, Some("")), Some(NO_DISPLAY_REFUSAL));
        assert!(WAYLAND_REFUSAL.contains("Wayland"));
        assert!(NO_DISPLAY_REFUSAL.contains("DISPLAY"));
    }

    /// #5015's review, m2 — a shell whose environment passes still asks the
    /// X server itself: a bare `DISPLAY=:0` reaching a Wayland desktop's
    /// Xwayland is refused, and so is a display no local socket reaches. A
    /// refused environment never asks the server.
    #[test]
    fn an_xwayland_server_behind_a_bare_display_is_refused() {
        let asked = std::cell::RefCell::new(Vec::<String>::new());
        let server = |answer: Option<bool>| {
            let asked = &asked;
            move |d: &str| {
                asked.borrow_mut().push(d.to_string());
                answer
            }
        };
        // ssh with DISPLAY=:0 into GNOME on Wayland: no Wayland variable.
        assert_eq!(
            linux_session_refusal(None, None, Some(" :0 "), server(Some(true))),
            Some(XWAYLAND_REFUSAL)
        );
        // A session that says X11 is still asked: the server decides.
        assert_eq!(
            linux_session_refusal(Some("x11"), None, Some(":0"), server(Some(true))),
            Some(XWAYLAND_REFUSAL)
        );
        // ssh -X: a forwarded display no local socket reaches.
        assert_eq!(
            linux_session_refusal(None, None, Some("localhost:10.0"), server(None)),
            Some(NO_LOCAL_X_REFUSAL)
        );
        assert_eq!(
            linux_session_refusal(Some("x11"), None, Some(":1"), server(Some(false))),
            None
        );
        assert_eq!(
            *asked.borrow(),
            [":0", ":0", "localhost:10.0", ":1"],
            "the server is asked about the display, trimmed"
        );
        // Refused by the environment: the server is never asked.
        let never = |_: &str| -> Option<bool> { panic!("asked the X server of a refused shell") };
        assert_eq!(
            linux_session_refusal(Some("wayland"), None, Some(":0"), never),
            Some(WAYLAND_REFUSAL)
        );
        assert_eq!(
            linux_session_refusal(Some("x11"), None, None, never),
            Some(NO_DISPLAY_REFUSAL)
        );
        assert!(XWAYLAND_REFUSAL.contains("Xwayland"));
        assert!(NO_LOCAL_X_REFUSAL.contains("ssh -X"));
    }

    /// m3 — a Mac window counts only once the window server showed it.
    #[test]
    fn a_mac_window_the_window_server_did_not_show_is_refused() {
        assert_eq!(mac_window_refusal(4711, true), None);
        assert_eq!(mac_window_refusal(0, true), Some(NOT_SHOWN_REFUSAL));
        assert_eq!(mac_window_refusal(-1, true), Some(NOT_SHOWN_REFUSAL));
        assert_eq!(mac_window_refusal(4711, false), Some(NOT_SHOWN_REFUSAL));
        assert!(NO_GUI_SESSION_REFUSAL.contains("roomler exec"));
        assert!(NO_GUI_SESSION_REFUSAL.contains("Terminal"));
    }

    /// m1 — the Mac window keeps key: a loss is taken back and said once, a
    /// run of losses is counted rather than flooding, a loss it cannot undo
    /// is a WARNING after [`KEY_LOOKS_BEFORE_WARNING`] looks, said once, and
    /// the run ends with the count.
    #[test]
    fn the_mac_window_takes_key_back_and_says_so() {
        let s = Duration::from_secs_f64;
        let mut w = KeyWatch::default();
        assert_eq!(w.look(true, true, true, s(0.5)), None, "key all along");
        assert_eq!(w.closing_line(), None, "never lost: nothing to say");
        // A click elsewhere at ~1 s; the next look takes key back at once.
        let line = w.look(false, true, true, s(1.0)).expect("a retake is said");
        assert!(
            line.contains("+1.0 s") && line.contains("took key back"),
            "{line}"
        );
        // Lost again 2 s later: within KEY_LINE_EVERY, counted, not said.
        assert_eq!(w.look(false, true, true, s(3.0)), None);
        assert_eq!(w.look(false, true, true, s(5.0)), None);
        // The next line after KEY_LINE_EVERY carries the two unsaid and this.
        let line = w.look(false, true, true, s(11.5)).expect("said again");
        assert!(
            line.contains("3 times") && line.contains("(4 in all)"),
            "{line}"
        );
        // AppKit finishes a retake between looks: counted at the next look.
        assert_eq!(
            w.look(false, false, true, s(30.0)),
            None,
            "one look without key"
        );
        let line = w.look(true, true, true, s(30.5)).expect("the late retake");
        assert!(line.contains("+30.5 s"), "{line}");
        // A loss it cannot undo: a WARNING at the second look, once.
        assert_eq!(w.look(false, false, true, s(50.0)), None);
        let warn = w.look(false, false, true, s(50.5)).expect("the warning");
        assert!(
            warn.contains("WARNING") && warn.contains("left-click the pad"),
            "{warn}"
        );
        assert_eq!(w.look(false, false, true, s(51.0)), None, "warned once");
        // A person's left-click on the pad makes it key: said, the warning
        // re-armed for a later loss.
        assert!(w.look(true, true, true, s(70.0)).is_some());
        assert_eq!(w.look(false, false, true, s(90.0)), None);
        assert!(
            w.look(false, false, true, s(90.5)).is_some(),
            "warned again"
        );
        assert_eq!(
            w.closing_line().as_deref(),
            Some("probe-target: the window took key back 6 times in this run")
        );
        let mut once = KeyWatch::default();
        once.look(false, true, true, s(1.0));
        assert_eq!(
            once.closing_line().as_deref(),
            Some("probe-target: the window took key back once in this run")
        );
        assert_eq!(KEY_LOOK_EVERY, Duration::from_millis(500));
    }

    /// #5017's review, m2 — the Mac window asks for key back only while the
    /// pointer is over it, so a prompt that needs key, or Terminal's Ctrl-C,
    /// keeps key while the pointer is elsewhere: no retake, no line, and no
    /// step towards the warning. Back over the pad, the next look retakes.
    #[test]
    fn the_mac_window_leaves_key_alone_while_the_pointer_is_elsewhere() {
        let s = Duration::from_secs_f64;
        assert!(retake_key(false, true), "not key, pointer over: ask");
        assert!(
            !retake_key(false, false),
            "not key, pointer elsewhere: leave it"
        );
        assert!(!retake_key(true, true), "key: nothing to ask");
        assert!(!retake_key(true, false));

        // The window, 72 × 40 points at the screen's bottom-right corner of a
        // 1512 × 982 point screen: AppKit's origin is bottom-left.
        let frame = (1440.0, 0.0, 72.0, 40.0);
        assert!(pointer_over(frame, (1476.0, 20.0)), "a cell's centre");
        assert!(pointer_over(frame, (1440.0, 0.0)), "the bottom-left edge");
        assert!(pointer_over(frame, (1512.0, 40.0)), "the top-right edge");
        assert!(!pointer_over(frame, (1439.5, 20.0)), "left of it");
        assert!(!pointer_over(frame, (1476.0, 40.5)), "above it");
        assert!(!pointer_over(frame, (700.0, 500.0)), "a prompt mid-screen");

        let mut w = KeyWatch::default();
        assert_eq!(w.look(true, true, true, s(0.5)), None, "key all along");
        // Terminal takes key for Ctrl-C, the pointer on Terminal: many looks,
        // none asks, none warns.
        for i in 0..10 {
            let at = s(1.0 + f64::from(i) * 0.5);
            assert_eq!(w.look(false, false, false, at), None, "{at:?}");
        }
        assert_eq!(w.closing_line(), None, "nothing was taken back");
        // A probe puts the pointer on the pad: the next look retakes.
        let line = w.look(false, true, true, s(7.0)).expect("a retake is said");
        assert!(line.contains("took key back"), "{line}");
        // A failed ask, then the pointer leaves: the leave is no step towards
        // the warning; it comes at the second failed ask.
        assert_eq!(w.look(false, false, true, s(20.0)), None, "one failed ask");
        assert_eq!(w.look(false, false, false, s(20.5)), None, "not asked");
        assert_eq!(w.look(false, false, false, s(21.0)), None, "not asked");
        let warn = w
            .look(false, false, true, s(21.5))
            .expect("the second failed ask warns");
        assert!(warn.contains("WARNING"), "{warn}");
        assert_eq!(
            w.closing_line().as_deref(),
            Some("probe-target: the window took key back once in this run")
        );
    }

    /// Paste the window into a `w × h` frame's bottom-right corner and read
    /// the frame the way the viewer does (BT.601 luma of the BGRA).
    pub(super) fn read_back(window: &[u8], w: u32, h: u32) -> Option<u16> {
        let mut frame = vec![0x22u8; (w * h * 4) as usize];
        let (wx, wy, _, _) = window_rect(0, 0, w, h);
        for row in 0..HEIGHT {
            let src = (row * WIDTH * 4) as usize;
            let dst = (((wy as u32 + row) * w + wx as u32) * 4) as usize;
            frame[dst..dst + (WIDTH * 4) as usize]
                .copy_from_slice(&window[src..src + (WIDTH * 4) as usize]);
        }
        decode_bgra(&frame, w, h)
    }

    /// Read a BGRA frame's bottom-right marker as the viewer does: BT.601
    /// luma, then the decoder at native size or a 2× or 4× downscale.
    pub(super) fn decode_bgra(frame: &[u8], w: u32, h: u32) -> Option<u16> {
        let luma: Vec<u8> = frame
            .chunks_exact(4)
            .map(|p| {
                let (b, g, r) = (u32::from(p[0]), u32::from(p[1]), u32::from(p[2]));
                (16 + (66 * r + 129 * g + 25 * b + 128) / 256) as u8
            })
            .collect();
        bench_marker::decode_luma_at(bench_marker::Corner::BottomRight, &luma, w, h, w as usize)
    }

    #[test]
    fn the_painted_cell_reads_back_from_the_frames_bottom_right() {
        for cell in [1, 7, 16] {
            assert_eq!(
                read_back(&render(Some(cell)), 1920, 1080),
                Some(cell),
                "cell {cell}"
            );
        }
    }

    #[test]
    fn before_the_first_move_the_marker_reads_as_nothing() {
        assert_eq!(read_back(&render(None), 1920, 1080), None);
    }

    /// N17 — the contract has one home here and one mirror in the viewer
    /// (`ui/src/composables/rcBench.ts`), which aims with it. Both suites pin
    /// the same vectors, but a change to both a constant and its own suite
    /// would still pass each. This reads the mirror itself, so the viewer
    /// cannot aim at a geometry the window no longer has.
    #[test]
    fn the_viewers_mirror_carries_this_geometry() {
        let ts = include_str!("../../../ui/src/composables/rcBench.ts");
        let line = ts
            .lines()
            .find(|l| l.trim_start().starts_with("export const PROBE_TARGET ="))
            .expect("rcBench.ts exports PROBE_TARGET on one line");
        let want = format!(
            "export const PROBE_TARGET = {{ width: {WIDTH}, height: {HEIGHT}, padH: {PAD_H}, \
             cells: {CELLS}, cellW: {CELL_W} }} as const"
        );
        assert_eq!(
            line.trim(),
            want,
            "rcBench.ts's PROBE_TARGET drifted from probe_target.rs"
        );
        // N5 — the cursor the viewer reads a cell out of.
        let line = ts
            .lines()
            .find(|l| l.trim_start().starts_with("export const PROBE_CURSOR ="))
            .expect("rcBench.ts exports PROBE_CURSOR on one line");
        let want = format!(
            "export const PROBE_CURSOR = {{ side: {CURSOR_W}, grid: {CURSOR_GRID} }} as const"
        );
        assert_eq!(line.trim(), want, "rcBench.ts's PROBE_CURSOR drifted");
        // The marker the viewer decodes: the same blocks, grid and margin.
        let marker = include_str!("../../../ui/src/workers/rc-bench-marker.ts");
        for (name, value) in [
            ("BLOCK", bench_marker::BLOCK),
            ("COLS", bench_marker::COLS),
            ("ROWS", bench_marker::ROWS),
            ("MARGIN", bench_marker::MARGIN),
        ] {
            let decl = format!("export const {name} = {value}");
            assert!(
                marker.lines().any(|l| l.trim() == decl),
                "rc-bench-marker.ts lacks `{decl}`: the viewer's decoder drifted from bench_marker.rs"
            );
        }
        // And the cell centre the viewer computes is this one's formula.
        assert!(
            ts.contains("x: monW - t.width + (cell - 1) * t.cellW + Math.floor(t.cellW / 2),")
                && ts.contains("y: monH - t.height + t.padH / 2,"),
            "rcBench.ts's probeTargetCellCentre no longer computes cell_centre's point"
        );
    }
}
