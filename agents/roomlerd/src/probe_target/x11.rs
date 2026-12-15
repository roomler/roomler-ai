// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomlerd probe-target` on X11 (FR-167 R12 part 3, N17): the window only.
//! The geometry, the pixels and what a move repaints are the contract's
//! (`super`).
//!
//! - **Where.** The monitor the X11 capture reads: `scrap::Display::primary`
//!   takes RandR's primary monitor, else its first active one
//!   ([`capture_monitor`]), and so does this window. Without RandR it is the
//!   root window, as the capture's would be.
//! - **Above.** An override-redirect window, so no window manager decorates,
//!   moves or stacks it, restacked above every 500 ms, as Windows re-asserts
//!   topmost: a window raised later would otherwise cover the corner.
//! - **The pixels.** [`super::render`]'s BGRA bytes are a 24- or 32-bit
//!   TrueColor screen's own Z-pixmap bytes, least significant byte first, so
//!   they go out as they are. Any other screen is refused ([`bgra_pixels`])
//!   rather than painted with colours the marker's decoder cannot read.
//! - **The pointer.** `MotionNotify` on the window, read through
//!   [`super::repaint_for`]. The wait between events is a `poll` on the
//!   connection, so a move paints as soon as it arrives.
//! - **The cursor (N5).** Each cell has its own core cursor, made from
//!   [`super::cell_cursor`]'s pixels ([`cell_cursor_x`]) and set as the
//!   window's cursor on the move that reaches the cell. The capture reads it
//!   through XFixes (`capture::x11_cursor`) and the cursor channel sends it.

use super::{
    CELLS, CURSOR_HOT, CURSOR_W, HEIGHT, WIDTH, cell_cursor, close_after, placement_line, render,
    repaint_for, window_rect,
};
use anyhow::{Context, Result, anyhow, bail};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ChangeGCAux, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, Cursor, EventMask, Gcontext, ImageFormat, ImageOrder, Rectangle, StackMode,
    VisualClass, Window, WindowClass,
};

/// Restack above this often, as the Windows window re-asserts topmost.
const TOPMOST: Duration = Duration::from_millis(500);
/// X11's right button.
const RIGHT_BUTTON: u8 = 3;
/// The window's background before its first paint: the marker area's grey.
const GREY: u32 = 0x0080_8080;

/// A monitor as RandR reports it: `(primary, x, y, width, height)`.
type Monitor = (bool, i16, i16, u16, u16);

/// The monitor the X11 capture reads (`scrap::Display::primary`): RandR's
/// primary, else its first active monitor. `None` without one.
fn capture_monitor(monitors: &[Monitor]) -> Option<(i32, i32, u32, u32)> {
    let m = monitors.iter().find(|m| m.0).or_else(|| monitors.first())?;
    (m.3 > 0 && m.4 > 0).then(|| {
        (
            i32::from(m.1),
            i32::from(m.2),
            u32::from(m.3),
            u32::from(m.4),
        )
    })
}

/// Whether [`super::render`]'s BGRA bytes are this screen's pixels as they
/// stand: a 24- or 32-bit TrueColor root visual with red in the third byte,
/// 32 bits a pixel, least significant byte first.
fn bgra_pixels(
    depth: u8,
    bits_per_pixel: Option<u8>,
    lsb_first: bool,
    true_color: bool,
    masks: (u32, u32, u32),
) -> bool {
    matches!(depth, 24 | 32)
        && bits_per_pixel == Some(32)
        && lsb_first
        && true_color
        && masks == (0x00FF_0000, 0x0000_FF00, 0x0000_00FF)
}

/// The window, open and mapped.
struct Target {
    win: Window,
    gc: Gcontext,
    depth: u8,
    /// `(x, y, w, h)` on the root, from [`window_rect`].
    rect: (i32, i32, u32, u32),
    /// The capture monitor's size.
    mon: (u32, u32),
    /// N5 — the cells' cursors, cell 1 first.
    cursors: Vec<Cursor>,
}

/// Each row's runs of pixels a predicate holds for, as one-pixel-high
/// rectangles, from BGRA pixels `side` wide.
fn runs(bgra: &[u8], side: u32, on: impl Fn(&[u8]) -> bool) -> Vec<Rectangle> {
    let mut out = Vec::new();
    for y in 0..side {
        let mut x = 0;
        while x < side {
            let at = |x: u32| &bgra[((y * side + x) * 4) as usize..][..4];
            if !on(at(x)) {
                x += 1;
                continue;
            }
            let start = x;
            while x < side && on(at(x)) {
                x += 1;
            }
            out.push(Rectangle {
                x: start as i16,
                y: y as i16,
                width: (x - start) as u16,
                height: 1,
            });
        }
    }
    out
}

/// N5 — `cell`'s cursor as a core X cursor, from [`cell_cursor`]'s pixels:
/// two depth-1 pixmaps filled with rectangles, so no bitmap's bit or byte
/// order is involved. A set source bit is the foreground, black, a clear one
/// the background, white; the mask holds the opaque pixels.
fn cell_cursor_x<C: Connection>(conn: &C, root: Window, cell: u16) -> Result<Cursor> {
    let px = cell_cursor(cell);
    let side = CURSOR_W as u16;
    let whole = Rectangle {
        x: 0,
        y: 0,
        width: side,
        height: side,
    };
    let (source, mask, gc) = (
        conn.generate_id()?,
        conn.generate_id()?,
        conn.generate_id()?,
    );
    conn.create_pixmap(1, source, root, side, side)?;
    conn.create_pixmap(1, mask, root, side, side)?;
    conn.create_gc(gc, source, &CreateGCAux::new().foreground(0))?;
    conn.poly_fill_rectangle(source, gc, &[whole])?;
    conn.poly_fill_rectangle(mask, gc, &[whole])?;
    conn.change_gc(gc, &ChangeGCAux::new().foreground(1))?;
    let black =
        |p: &[u8]| p[3] >= 0x80 && u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) < 0x180;
    conn.poly_fill_rectangle(source, gc, &runs(&px, CURSOR_W, black))?;
    conn.poly_fill_rectangle(mask, gc, &runs(&px, CURSOR_W, |p| p[3] >= 0x80))?;
    let cursor = conn.generate_id()?;
    conn.create_cursor(
        cursor,
        source,
        mask,
        0,
        0,
        0,
        0xFFFF,
        0xFFFF,
        0xFFFF,
        CURSOR_HOT.0 as u16,
        CURSOR_HOT.1 as u16,
    )?;
    conn.free_gc(gc)?;
    conn.free_pixmap(source)?;
    conn.free_pixmap(mask)?;
    Ok(cursor)
}

impl Target {
    fn open<C: Connection>(conn: &C, screen_num: usize) -> Result<Self> {
        let setup = conn.setup();
        let screen = setup
            .roots
            .get(screen_num)
            .ok_or_else(|| anyhow!("the X display has no screen {screen_num}"))?;
        let depth = screen.root_depth;
        let bpp = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .map(|f| f.bits_per_pixel);
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == screen.root_visual);
        if !bgra_pixels(
            depth,
            bpp,
            setup.image_byte_order == ImageOrder::LSB_FIRST,
            visual.map(|v| v.class) == Some(VisualClass::TRUE_COLOR),
            visual.map_or((0, 0, 0), |v| (v.red_mask, v.green_mask, v.blue_mask)),
        ) {
            bail!(
                "this X screen's pixels are not 32-bit BGRX (depth {depth}, {bpp:?} bits a \
                 pixel): probe-target paints BGRX, and the viewer could not read its marker"
            );
        }
        // The capture's monitor. A server without RandR 1.5 answers an error
        // here, and the capture then reads the root, as the window does.
        let monitors: Vec<Monitor> = conn
            .randr_get_monitors(screen.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.monitors
                    .iter()
                    .map(|m| (m.primary, m.x, m.y, m.width, m.height))
                    .collect()
            })
            .unwrap_or_default();
        let (left, top, mon_w, mon_h) = capture_monitor(&monitors).unwrap_or((
            0,
            0,
            u32::from(screen.width_in_pixels),
            u32::from(screen.height_in_pixels),
        ));
        if mon_w < WIDTH || mon_h < HEIGHT {
            bail!("the monitor is {mon_w}x{mon_h}: too small for the {WIDTH}x{HEIGHT} window");
        }
        let rect = window_rect(left, top, mon_w, mon_h);
        let (x, y, w, h) = rect;
        let win = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            screen.root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(GREY)
                .override_redirect(1)
                // The press too: the right-click's release comes to the
                // client that took the press's implicit grab.
                .event_mask(
                    EventMask::POINTER_MOTION
                        | EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE,
                ),
        )?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;
        let cursors = (1..=CELLS)
            .map(|cell| cell_cursor_x(conn, screen.root, cell))
            .collect::<Result<Vec<_>>>()
            .context("making the cells' cursors")?;
        conn.map_window(win)?;
        conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        conn.flush()?;
        Ok(Self {
            win,
            gc,
            depth,
            rect,
            mon: (mon_w, mon_h),
            cursors,
        })
    }

    fn paint<C: Connection>(&self, conn: &C, value: Option<u16>) -> Result<()> {
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            self.win,
            self.gc,
            WIDTH as u16,
            HEIGHT as u16,
            0,
            0,
            0,
            self.depth,
            &render(value),
        )?;
        conn.flush()?;
        Ok(())
    }

    /// Serve the window until `deadline`, a right-click on it, or `stop`,
    /// then take it down. `fd` is the connection's socket.
    fn serve<C: Connection>(
        self,
        conn: &C,
        fd: RawFd,
        deadline: Instant,
        stop: &AtomicBool,
    ) -> Result<()> {
        let served = self.serve_until(conn, fd, deadline, stop);
        let _ = conn.destroy_window(self.win);
        let _ = conn.free_gc(self.gc);
        for cursor in &self.cursors {
            let _ = conn.free_cursor(*cursor);
        }
        let _ = conn.flush();
        served
    }

    fn serve_until<C: Connection>(
        &self,
        conn: &C,
        fd: RawFd,
        deadline: Instant,
        stop: &AtomicBool,
    ) -> Result<()> {
        let mut painted: Option<u16> = None;
        let mut restack_at = Instant::now() + TOPMOST;
        loop {
            // Every event already read, before the next wait.
            while let Some(ev) = conn.poll_for_event()? {
                match ev {
                    Event::MotionNotify(e) if e.event == self.win => {
                        if let Some(cell) =
                            repaint_for(painted, i32::from(e.event_x), i32::from(e.event_y))
                        {
                            painted = Some(cell);
                            if let Some(cursor) = self.cursors.get(usize::from(cell) - 1) {
                                conn.change_window_attributes(
                                    self.win,
                                    &ChangeWindowAttributesAux::new().cursor(*cursor),
                                )?;
                            }
                            self.paint(conn, painted)?;
                        }
                    }
                    Event::Expose(e) if e.window == self.win && e.count == 0 => {
                        self.paint(conn, painted)?;
                    }
                    Event::ButtonRelease(e) if e.event == self.win && e.detail == RIGHT_BUTTON => {
                        return Ok(());
                    }
                    _ => {}
                }
            }
            let now = Instant::now();
            if now >= deadline || stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if now >= restack_at {
                conn.configure_window(
                    self.win,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )?;
                conn.flush()?;
                restack_at = now + TOPMOST;
            }
            wait_readable(fd, deadline.min(restack_at).saturating_duration_since(now))?;
        }
    }
}

/// Wait for the X connection to have something to read, at most `wait`.
fn wait_readable(fd: RawFd, wait: Duration) -> Result<()> {
    let ms = i32::try_from(wait.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, for the call's length.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e).context("waiting on the X connection");
        }
    }
    Ok(())
}

pub(super) fn run(seconds: u64) -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None)
        .context("connecting to the X display (run probe-target in the signed-in X11 session)")?;
    let deadline = Instant::now() + close_after(seconds);
    let target = Target::open(&conn, screen_num)?;
    println!(
        "{}",
        placement_line(target.rect, target.mon, "X11 capture monitor", seconds)
    );
    println!("probe-target: each cell shows its own cursor (N5)");
    let fd = conn.stream().as_raw_fd();
    target.serve(&conn, fd, deadline, &AtomicBool::new(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe_target::{cell_centre, cursor_cell};
    use x11rb::protocol::xfixes::ConnectionExt as _;

    /// N5 — the rectangles a cursor is built from cover exactly the pixels
    /// they are for, so the core cursor is the contract's image.
    #[test]
    fn a_cells_cursor_is_built_from_its_own_pixels() {
        for cell in 1..=CELLS {
            let px = cell_cursor(cell);
            let mut drawn = vec![false; (CURSOR_W * CURSOR_W) as usize];
            let black = |p: &[u8]| p[0] == 0;
            for r in runs(&px, CURSOR_W, black) {
                assert_eq!(r.height, 1);
                for x in r.x..r.x + r.width as i16 {
                    let i = (r.y as u32 * CURSOR_W + x as u32) as usize;
                    assert!(!drawn[i], "cell {cell}: a pixel drawn twice");
                    drawn[i] = true;
                }
            }
            for (i, p) in px.chunks_exact(4).enumerate() {
                assert_eq!(drawn[i], black(p), "cell {cell}: pixel {i}");
            }
            let opaque: u32 = runs(&px, CURSOR_W, |p| p[3] >= 0x80)
                .iter()
                .map(|r| u32::from(r.width))
                .sum();
            assert_eq!(
                opaque,
                CURSOR_W * CURSOR_W,
                "cell {cell}: every pixel opaque"
            );
        }
    }

    #[test]
    fn the_window_goes_on_the_monitor_the_capture_reads() {
        // RandR's primary, wherever it is in the list.
        let two = [(false, 0, 0, 1920, 1080), (true, 1920, 0, 2560, 1440)];
        assert_eq!(capture_monitor(&two), Some((1920, 0, 2560, 1440)));
        // No primary: the first, as `scrap::Display::primary` takes it.
        let none = [(false, 0, 0, 1280, 1024), (false, 1280, 0, 1920, 1080)];
        assert_eq!(capture_monitor(&none), Some((0, 0, 1280, 1024)));
        // Nothing usable: the caller falls back to the root.
        assert_eq!(capture_monitor(&[]), None);
        assert_eq!(capture_monitor(&[(true, 0, 0, 0, 0)]), None);
    }

    #[test]
    fn only_a_bgrx_screen_is_painted() {
        let rgb = (0x00FF_0000, 0x0000_FF00, 0x0000_00FF);
        assert!(bgra_pixels(24, Some(32), true, true, rgb));
        assert!(bgra_pixels(32, Some(32), true, true, rgb));
        // 16-bit, packed 24-bit, big-endian, a palette, swapped masks: no.
        assert!(!bgra_pixels(
            16,
            Some(16),
            true,
            true,
            (0xF800, 0x07E0, 0x001F)
        ));
        assert!(!bgra_pixels(24, Some(24), true, true, rgb));
        assert!(!bgra_pixels(24, Some(32), false, true, rgb));
        assert!(!bgra_pixels(8, Some(8), true, false, (0, 0, 0)));
        assert!(!bgra_pixels(
            24,
            Some(32),
            true,
            true,
            (0xFF, 0xFF00, 0x00FF_0000)
        ));
        assert!(!bgra_pixels(24, None, true, true, rgb));
    }

    /// N17 — against a REAL X server (the Xvfb lane sets `ROOMLERD_TEST_X11=1`,
    /// which makes a missing server a failure): a pointer move onto a cell
    /// paints that cell's number where the capture reads it, the bottom-right
    /// corner of its monitor, and the decoder the viewer mirrors reads it back.
    #[test]
    fn x11_real_a_move_onto_a_cell_paints_its_number_in_the_capture_corner() {
        if std::env::var("ROOMLERD_TEST_X11").as_deref() != Ok("1") {
            eprintln!("ROOMLERD_TEST_X11 unset — skipping (the Xvfb lane sets it)");
            return;
        }
        let (conn, screen_num) = x11rb::connect(None).expect("the lane's X server");
        let target = Target::open(&conn, screen_num).expect("the window opens");
        let (x, y, _, _) = target.rect;
        let (mon_w, mon_h) = target.mon;
        let (left, top) = (
            x + WIDTH as i32 - mon_w as i32,
            y + HEIGHT as i32 - mon_h as i32,
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_for_window = stop.clone();
        let fd = conn.stream().as_raw_fd();
        let window = std::thread::spawn(move || {
            target.serve(
                &conn,
                fd,
                Instant::now() + Duration::from_secs(60),
                &stop_for_window,
            )
        });

        // A second client, as the capture and the injector are.
        let (c2, s2) = x11rb::connect(None).expect("a second X connection");
        let root = c2.setup().roots[s2].root;
        // The monitor's bottom-right corner, wide enough for the decoder's
        // bottom-right grid: what a frame of that monitor carries there.
        let (rw, rh) = (2 * WIDTH, HEIGHT);
        let read = || -> Option<u16> {
            let img = c2
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    (left + mon_w as i32 - rw as i32) as i16,
                    (top + mon_h as i32 - rh as i32) as i16,
                    rw as u16,
                    rh as u16,
                    !0,
                )
                .ok()?
                .reply()
                .ok()?;
            crate::probe_target::tests::decode_bgra(&img.data, rw, rh)
        };
        let reads = |want: Option<u16>| -> bool {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                if read() == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            false
        };
        let warp = |px: u32, py: u32| {
            c2.warp_pointer(
                x11rb::NONE,
                root,
                0,
                0,
                0,
                0,
                (left + px as i32) as i16,
                (top + py as i32) as i16,
            )
            .expect("warp");
            c2.flush().expect("flush");
        };

        // N5 — the cursor XFixes reports, through the capture's own reader
        // (`x11_cursor::shape_of`), as the cursor channel would send it.
        c2.xfixes_query_version(5, 0)
            .expect("XFixes")
            .reply()
            .expect("XFixes' version");
        let shown = || -> Option<u16> {
            let r = c2.xfixes_get_cursor_image().ok()?.reply().ok()?;
            let shape = crate::capture::x11_cursor::shape_of(
                (u32::from(r.width), u32::from(r.height)),
                (i32::from(r.xhot), i32::from(r.yhot)),
                &r.cursor_image,
                None,
            )?;
            cursor_cell(&shape.info.bgra, shape.info.width, shape.info.height)
        };
        let shows = |want: u16| -> bool {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                if shown() == Some(want) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            false
        };

        for cell in [7u16, 12, 1, 16] {
            let (cx, cy) = cell_centre(mon_w, mon_h, cell).expect("centre");
            warp(cx, cy);
            assert!(
                reads(Some(cell)),
                "a move onto cell {cell} never painted it: the corner reads {:?}",
                read()
            );
            assert!(
                shows(cell),
                "a move onto cell {cell} never showed its cursor: XFixes reads {:?}",
                shown()
            );
        }
        // Onto the marker area: no cell, so the number shown stays.
        warp(mon_w - WIDTH / 2, mon_h - 20);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(read(), Some(16), "a move off the pad repainted the marker");

        stop.store(true, Ordering::Release);
        window
            .join()
            .expect("the window's thread")
            .expect("the window served without an error");
        println!(
            "x11-real: probe-target painted cells 7, 12, 1 and 16 where the capture reads them"
        );
        println!(
            "x11-real: probe-target showed the cursors of cells 7, 12, 1 and 16 as the capture reads them"
        );
    }

    /// #5015's review, m2 — against a REAL X server: the refusal asks the
    /// server itself, as the capture does. Xvfb runs; the same Xvfb with an
    /// `XWAYLAND0` RandR monitor (how an Xwayland before 23.1 is known,
    /// `capture::xwayland_probe_tests`) is refused whatever the environment
    /// says, and a display only TCP reaches is refused without a connect.
    /// ⚠️ It adds that monitor to the SHARED Xvfb, so run it with
    /// `--test-threads=1` as CI does (#5017's review, n5): beside the cell
    /// test or `capture::xwayland_probe_tests` it races their monitor read.
    #[test]
    fn x11_real_an_xwayland_server_is_refused_before_anything_opens() {
        use crate::probe_target::{NO_LOCAL_X_REFUSAL, XWAYLAND_REFUSAL, linux_session_refusal};
        use x11rb::protocol::randr::MonitorInfo;
        use x11rb::wrapper::ConnectionExt as _;
        if std::env::var("ROOMLERD_TEST_X11").as_deref() != Ok("1") {
            eprintln!("ROOMLERD_TEST_X11 unset — skipping (the Xvfb lane sets it)");
            return;
        }
        let display = std::env::var("DISPLAY").expect("ROOMLERD_TEST_X11=1 but DISPLAY is unset");
        let probe = crate::capture::x_server_xwayland;
        assert_eq!(
            linux_session_refusal(None, None, Some(&display), probe),
            None,
            "Xvfb on {display} was refused: every X11 host would be"
        );
        let (conn, screen) = x11rb::connect(Some(&display)).expect("the lane's X server");
        let root = conn.setup().roots[screen].root;
        conn.randr_query_version(1, 5).unwrap().reply().unwrap();
        let name = conn
            .intern_atom(false, b"XWAYLAND0")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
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
        // A bare DISPLAY (ssh with DISPLAY=:0), and a session that says X11.
        let bare = linux_session_refusal(None, None, Some(&display), probe);
        let x11 = linux_session_refusal(Some("x11"), None, Some(&display), probe);
        conn.randr_delete_monitor(root, name).unwrap();
        conn.sync().unwrap();
        assert_eq!(
            bare,
            Some(XWAYLAND_REFUSAL),
            "a bare DISPLAY on Xwayland ran"
        );
        assert_eq!(
            x11,
            Some(XWAYLAND_REFUSAL),
            "an X11-typed shell on Xwayland ran"
        );
        assert_eq!(
            linux_session_refusal(None, None, Some(&display), probe),
            None,
            "and once the monitor is gone, the server is plain X again"
        );
        // `ssh -X`'s display: a host name, so TCP only, never connected to.
        assert_eq!(
            linux_session_refusal(None, None, Some("localhost:10.0"), probe),
            Some(NO_LOCAL_X_REFUSAL)
        );
        println!(
            "x11-real: probe-target refuses an Xwayland server behind a bare DISPLAY and runs on Xvfb"
        );
    }
}
