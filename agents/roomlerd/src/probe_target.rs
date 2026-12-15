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
//! | macOS | `mac` (`viewer-indicator-macos`) | a borderless `NSWindow` at the screen-saver level, sized in points so its backing holds exactly 144 × 80 pixels | `mouseMoved:` through an always-active tracking area | its level is above the Dock and the menu bar |
//! | Linux, X11 | `x11` (`scrap-capture`) | an override-redirect window on the RandR primary monitor, the one the X11 capture reads | `MotionNotify` | restacked above every 500 ms |
//! | Linux, Wayland | none: [`linux_session_refusal`] | — | — | — |
//!
//! ⚠️ **Wayland has no way to place the window.** A Wayland client cannot
//! choose its position or stay above other windows, and an Xwayland window is
//! placed and stacked by the compositor, so the marker would not land in the
//! corner the viewer reads. On a Wayland session `probe-target` refuses with
//! that reason, before it opens anything, rather than open a window in the
//! wrong place and let a run time nothing.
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

/// Why a Linux session cannot run the window, or `None` when it can: an X11
/// session with a display. Read from the session's own environment
/// (`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`), so a terminal in a
/// Wayland session refuses even though Xwayland gives it a `DISPLAY`. A pure
/// function, so every OS's test lane reads its cases.
pub fn linux_session_refusal(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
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
    if set(display).is_none() {
        return Some(NO_DISPLAY_REFUSAL);
    }
    None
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
        let r = linux_session_refusal;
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
