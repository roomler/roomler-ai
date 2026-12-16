// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomlerd probe-target` on macOS (FR-167 R12 part 3, N17): the window
//! only. The geometry, the pixels and what a move repaints are the
//! contract's (`super`).
//!
//! - **Where.** The primary screen (the menu bar's, `NSScreen.screens[0]`),
//!   which is the display the capture streams (`CGMainDisplayID`), flush in
//!   its bottom-right corner. AppKit places windows in points, and the
//!   capture reads pixels, so the window is `144 / scale × 80 / scale` points:
//!   exactly 144 × 80 pixels of its backing at the screen's scale.
//! - **Above.** The screen-saver level, above the Dock and the menu bar, on
//!   every Space and over a full-screen app. The capture (`CGDisplayStream`)
//!   streams every window on the display, so nothing hides it from a session.
//! - **The pixels.** [`super::render`]'s bytes, drawn 1:1 into the backing
//!   through a device-RGB bitmap: no colour matching, no interpolation.
//! - **The pointer.** `mouseMoved:` through an always-active tracking area,
//!   which reaches a window of an app that is not active, as this one never
//!   is. The point is in points; times the scale it is the pixel the
//!   contract's cells are in. The injector posts real `MouseMoved` events
//!   (`CGEventPost`), which is what a tracking area hears.
//! - **The cursor.** ⚠️ The Mac's capture draws the pointer INTO its frames
//!   (`kCGDisplayStreamShowCursor`, the vendored scrap patch), and the system
//!   arrow parked on the pad would cover the marker's top blocks, so no probe
//!   would read. Over its pad the window shows [`super::pad_cursor`], which
//!   stays inside the pad. Only a key window or an active app sets the
//!   cursor, so the window is a non-activating panel that becomes key: it
//!   takes the keyboard from the app in front without activating this
//!   process or raising anything. It says on its line whether it became key.
//!   Anything else can take key later (a click elsewhere, Approve on a
//!   consent panel as the viewer reconnects), so the window looks every
//!   500 ms and takes key back, and says so ([`super::KeyWatch`], #5015's
//!   review, m1). It asks only while the pointer is over it (#5017's review,
//!   m2), so a prompt that needs key, or Ctrl-C in Terminal, is not fought.
//! - **The session.** Only a process in the person's GUI login session can
//!   put a window on their screen, so a start over `roomler exec`, `roomler
//!   ssh` or launchd is refused before any window is made, and a window the
//!   window server did not show is refused before a run starts (m3).
//!
//! ⚠️ Every AppKit call is the main thread's. `roomlerd` hands its main thread
//! to AppKit under `viewer-indicator-macos` (`app::main`, FR-27), and the
//! command runs on the daemon's own thread, so the window is opened and
//! closed by jobs the main loop runs ([`crate::indicator::mac::on_main`]),
//! and the main loop's pump dispatches its events.

use super::{
    CURSOR_HOT, CURSOR_W, HEIGHT, KEY_LOOK_EVERY, KeyWatch, NO_GUI_SESSION_REFUSAL, WIDTH,
    close_after, mac_window_refusal, pad_cursor, placement_line, pointer_over, render, repaint_for,
    retake_key,
};
use anyhow::{Context, Result, anyhow, bail};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSEvent,
    NSGraphicsContext, NSImage, NSImageInterpolation, NSPanel, NSResponder, NSScreen,
    NSScreenSaverWindowLevel, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The number the marker carries; 0 = none yet (one window per process).
static VALUE: AtomicU32 = AtomicU32::new(0);
/// Set by a right-click on the window; read by the command's thread.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// How long the command waits for the main loop to start pumping, and for
/// each job it hands it.
const MAIN_WAIT: Duration = Duration::from_secs(5);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// m3 — whether this process is in a GUI login session: CoreGraphics
/// answers no session dictionary to one outside it (a root LaunchDaemon, a
/// command over `roomler exec` or `roomler ssh`), as keep busy reads it
/// (`keep_busy::host_mac`). Any thread, no window.
fn in_gui_session() -> bool {
    // SAFETY: no preconditions; NULL outside a GUI session.
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return false;
    }
    // SAFETY: a Copy result, so ours, released once here.
    unsafe { CFRelease(dict) };
    true
}

thread_local! {
    /// The window and its view, the main thread's alone.
    static WINDOW: RefCell<Option<(Retained<TargetPanel>, Retained<TargetView>)>> =
        const { RefCell::new(None) };
    /// The cursor shown over the pad.
    static CURSOR: RefCell<Option<Retained<NSCursor>>> = const { RefCell::new(None) };
    /// Pixels per point of the window's backing.
    static SCALE: Cell<f64> = const { Cell::new(1.0) };
}

fn painted() -> Option<u16> {
    match VALUE.load(Ordering::Acquire) {
        0 => None,
        v => Some(v as u16),
    }
}

/// Show the pad's cursor. Effective while the window is key.
fn set_pad_cursor() {
    CURSOR.with_borrow(|c| {
        if let Some(c) = c {
            c.set();
        }
    });
}

define_class!(
    // SAFETY:
    // - NSPanel's only subclassing requirement is the main thread, which
    //   `MainThreadOnly` makes the compiler's.
    // - `TargetPanel` has no ivars and does not implement `Drop`.
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RoomlerProbeTargetPanel"]
    struct TargetPanel;

    impl TargetPanel {
        /// A borderless window is never key by default, and only a key
        /// window's cursor holds while this app is not the active one.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

impl TargetPanel {
    fn new(mtm: MainThreadMarker, rect: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        // SAFETY: NSWindow's designated initialiser, on a freshly allocated
        // instance with no ivars to set.
        unsafe {
            msg_send![
                super(this),
                initWithContentRect: rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        }
    }
}

define_class!(
    // SAFETY:
    // - NSView's only subclassing requirement is the main thread, which
    //   `MainThreadOnly` makes the compiler's.
    // - `TargetView` has no ivars and does not implement `Drop`.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RoomlerProbeTargetView"]
    struct TargetView;

    impl TargetView {
        /// A click reaches the window without first activating the app.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            set_pad_cursor();
            self.moved(event);
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            set_pad_cursor();
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, _event: &NSEvent) {
            CLOSED.store(true, Ordering::Release);
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw();
        }
    }
);

impl TargetView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSView's designated initialiser, on a freshly allocated
        // instance with no ivars to set.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// The pointer's pixel in the window, top-down as the contract's cells
    /// are, through [`repaint_for`].
    fn moved(&self, event: &NSEvent) {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        let scale = SCALE.get();
        // The view is not flipped: its y grows upwards from the bottom.
        let x = (p.x * scale).floor() as i32;
        let y = ((bounds.size.height - p.y) * scale).floor() as i32;
        if let Some(cell) = repaint_for(painted(), x, y) {
            VALUE.store(u32::from(cell), Ordering::Release);
            self.setNeedsDisplay(true);
            // Draw now, in this event's dispatch, not at the loop's next pass.
            self.displayIfNeeded();
        }
    }

    fn draw(&self) {
        let Some(rep) = bitmap(&render(painted()), WIDTH, HEIGHT) else {
            return;
        };
        if let Some(ctx) = NSGraphicsContext::currentContext() {
            ctx.setImageInterpolation(NSImageInterpolation::None);
        }
        // The view's bounds are 144 × 80 pixels of backing: drawn 1:1.
        let _ = rep.drawInRect(self.bounds());
    }
}

/// BGRA pixels as a device-RGB bitmap (no colour matching), RGBA.
fn bitmap(bgra: &[u8], w: u32, h: u32) -> Option<Retained<NSBitmapImageRep>> {
    let len = (w * h * 4) as usize;
    if bgra.len() != len {
        return None;
    }
    // SAFETY: a null `planes` asks the rep to allocate its own buffer;
    // `NSDeviceRGBColorSpace` is AppKit's constant, read once here.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            w as isize,
            h as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            (w * 4) as isize,
            32,
        )
    }?;
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    // SAFETY: the rep allocated `bytesPerRow × pixelsHigh` bytes, exactly
    // `len`, and nothing else holds them while it is drawn from this thread.
    let dst = unsafe { std::slice::from_raw_parts_mut(data, len) };
    for (d, s) in dst.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
        d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
    }
    Some(rep)
}

/// [`pad_cursor`] as an NSCursor at the screen's scale: `CURSOR_W` pixels.
fn make_cursor(scale: f64) -> Option<Retained<NSCursor>> {
    let rep = bitmap(&pad_cursor(), CURSOR_W, CURSOR_W)?;
    let side = f64::from(CURSOR_W) / scale;
    let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(side, side));
    image.addRepresentation(&rep);
    let hot = NSPoint::new(
        f64::from(CURSOR_HOT.0) / scale,
        f64::from(CURSOR_HOT.1) / scale,
    );
    Some(NSCursor::initWithImage_hotSpot(
        NSCursor::alloc(),
        &image,
        hot,
    ))
}

/// Where the window went: its rectangle in the screen's pixels, top-down
/// from the screen's top-left as on the other platforms, the screen's size
/// in pixels, and whether the window became key.
type Placed = ((i32, i32, u32, u32), (u32, u32), bool);

/// Open the window on the primary screen. MAIN THREAD ONLY.
fn open(mtm: MainThreadMarker) -> Result<Placed> {
    let screen = NSScreen::screens(mtm)
        .to_vec()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("AppKit reports no screen"))?;
    let frame = screen.frame();
    let scale = screen.backingScaleFactor();
    if !(scale.is_finite() && scale >= 1.0) {
        bail!("the screen reports a backing scale of {scale}");
    }
    let mon_w = (frame.size.width * scale).round() as u32;
    let mon_h = (frame.size.height * scale).round() as u32;
    if mon_w < WIDTH || mon_h < HEIGHT {
        bail!("the screen is {mon_w}x{mon_h}: too small for the {WIDTH}x{HEIGHT} window");
    }
    let size = NSSize::new(f64::from(WIDTH) / scale, f64::from(HEIGHT) / scale);
    // AppKit's origin is the BOTTOM-left: the bottom-right corner is the
    // frame's right edge less the width, at the frame's own bottom.
    let origin = NSPoint::new(
        frame.origin.x + frame.size.width - size.width,
        frame.origin.y,
    );
    let window = TargetPanel::new(mtm, NSRect::new(origin, size));
    // A plain NSWindow is released when it closes, and its `Retained`
    // releases it again: objc2-app-kit requires this outside a controller.
    // SAFETY: set before the window is ever closed.
    unsafe { window.setReleasedWhenClosed(false) };
    // m3 — made with its device at once (`defer: false`): a number of 0 or
    // less is a window server that does not serve this process.
    if let Some(why) = mac_window_refusal(window.windowNumber(), true) {
        window.close();
        bail!(why);
    }
    window.setLevel(NSScreenSaverWindowLevel);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    window.setOpaque(true);
    window.setHasShadow(false);
    window.setIgnoresMouseEvents(false);
    window.setAcceptsMouseMovedEvents(true);
    // The window's own scale: the one its backing is drawn at.
    let scale = window.backingScaleFactor();
    SCALE.set(scale);
    CURSOR.with_borrow_mut(|c| *c = make_cursor(scale));

    let view = TargetView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), size));
    // The owner, the view, outlives its areas, which it holds.
    let owner: &AnyObject = &view;
    let whole = NSRect::new(NSPoint::new(0.0, 0.0), size);
    for options in [
        // The pointer, whether or not this app or window is active.
        NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect,
        // The cursor, which AppKit updates only for a key window.
        NSTrackingAreaOptions::CursorUpdate
            | NSTrackingAreaOptions::ActiveInKeyWindow
            | NSTrackingAreaOptions::InVisibleRect,
    ] {
        // SAFETY: a fresh allocation for the designated initialiser.
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                whole,
                options,
                Some(owner),
                None,
            )
        };
        view.addTrackingArea(&area);
    }
    let content: &NSView = &view;
    window.setContentView(Some(content));
    // Key without activating this process (a non-activating panel): the
    // pad's cursor needs a key window, and the person's app stays in front.
    window.makeKeyAndOrderFront(None);
    window.orderFrontRegardless();
    if let Some(why) = mac_window_refusal(window.windowNumber(), window.isVisible()) {
        window.close();
        CURSOR.with_borrow_mut(|c| *c = None);
        bail!(why);
    }
    let key = window.isKeyWindow();

    let x = mon_w as i32 - WIDTH as i32;
    let y = mon_h as i32 - HEIGHT as i32;
    WINDOW.with_borrow_mut(|w| *w = Some((window, view)));
    Ok(((x, y, WIDTH, HEIGHT), (mon_w, mon_h), key))
}

/// m1 — whether the window was key, whether it is after asking for key back,
/// and whether the pointer was over it; `None` once it is gone. #5017's
/// review, m2: it asks only while the pointer is over it ([`retake_key`]),
/// so a prompt that needs key, or Terminal, keeps key while the pointer is
/// elsewhere. MAIN THREAD ONLY.
fn keep_key(_mtm: MainThreadMarker) -> Option<(bool, bool, bool)> {
    WINDOW.with_borrow(|w| {
        let (window, _view) = w.as_ref()?;
        let was = window.isKeyWindow();
        // Both in screen points, origin bottom-left.
        let f = window.frame();
        let p = NSEvent::mouseLocation();
        let over = pointer_over(
            (f.origin.x, f.origin.y, f.size.width, f.size.height),
            (p.x, p.y),
        );
        if retake_key(was, over) {
            // A non-activating panel: key again without activating this
            // process or raising the person's app.
            window.makeKeyWindow();
            if window.isKeyWindow() {
                set_pad_cursor();
            }
        }
        Some((was, window.isKeyWindow(), over))
    })
}

/// Take the window down. MAIN THREAD ONLY.
fn close(_mtm: MainThreadMarker) {
    if let Some((window, _view)) = WINDOW.with_borrow_mut(Option::take) {
        window.close();
    }
    CURSOR.with_borrow_mut(|c| *c = None);
}

pub(super) fn run(seconds: u64) -> Result<()> {
    // m3 — first, before any wait or window: a process outside the person's
    // GUI session cannot reach their screen.
    if !in_gui_session() {
        bail!(NO_GUI_SESSION_REFUSAL);
    }
    // `app::main` starts this command's thread before the main loop pumps.
    let started = Instant::now();
    while !crate::indicator::mac::main_loop_running() {
        if started.elapsed() > MAIN_WAIT {
            bail!(
                "the AppKit main loop is not running in this process, so no window can \
                 open: probe-target needs the main thread `app::main` hands to AppKit"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let deadline = Instant::now() + close_after(seconds);
    let (rect, mon, key) = crate::indicator::mac::on_main(MAIN_WAIT, open)
        .ok_or_else(|| anyhow!("the main thread did not open the window"))?
        .context("opening the window")?;
    println!(
        "{}",
        placement_line(rect, mon, "primary screen (pixels)", seconds)
    );
    if key {
        println!("probe-target: the window is key: the pointer over its pad is its own cursor");
    } else {
        println!(
            "probe-target: WARNING the window did not become key, so the system arrow may \
             cover the marker in the captured frames and probes may read nothing"
        );
    }
    let opened = Instant::now();
    let mut watch = KeyWatch::default();
    let mut next_look = opened + KEY_LOOK_EVERY;
    while Instant::now() < deadline && !CLOSED.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
        if Instant::now() < next_look {
            continue;
        }
        // m1 — a late answer is no look: the next one comes 500 ms on.
        if let Some(Some((was, now, over))) = crate::indicator::mac::on_main(MAIN_WAIT, keep_key)
            && let Some(line) = watch.look(was, now, over, opened.elapsed())
        {
            println!("{line}");
        }
        next_look = Instant::now() + KEY_LOOK_EVERY;
    }
    let _ = crate::indicator::mac::on_main(MAIN_WAIT, close);
    if let Some(line) = watch.closing_line() {
        println!("{line}");
    }
    Ok(())
}
