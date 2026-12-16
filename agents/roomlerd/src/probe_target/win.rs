// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomlerd probe-target` on Windows: the window only. The geometry, the
//! pixels, the cells' cursors and what a move repaints are the contract's
//! (`super`).
//!
//! N5: each cell shows its own cursor ([`super::cell_cursor`]), an `HCURSOR`
//! made once from the contract's pixels and set on `WM_SETCURSOR` and on the
//! move that reaches another cell. The capture's cursor tracker reads it by
//! its handle (`capture::cursor`), and the cursor channel sends the new image.

use super::{
    CELLS, CURSOR_HOT, CURSOR_W, HEIGHT, WIDTH, cell_at, cell_cursor, close_after, placement_line,
    render, repaint_for, window_rect,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateBitmap, CreateDIBSection,
    DIB_RGB_COLORS, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT, ScreenToClient,
    SetDIBitsToDevice,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HCURSOR, HTCLIENT, HWND_TOPMOST, ICONINFO,
    IDC_ARROW, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage, RegisterClassExW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetTimer, SetWindowPos, TranslateMessage, WM_DESTROY,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

/// Re-assert topmost this often: the taskbar is topmost too, and wins
/// the corner back whenever it is activated.
const TOPMOST_TIMER: usize = 1;
const TOPMOST_MS: u32 = 500;
const CLOSE_TIMER: usize = 2;

/// The number the marker carries; 0 = none yet. The window procedure is
/// a plain `extern "system"` function, so its one piece of state lives
/// here (one window per process).
static VALUE: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// N5 — the cells' cursors, cell 1 first, made on the window's thread and
    /// read by its window procedure. A null entry is a cursor that could not
    /// be made: that cell keeps the class arrow.
    static CURSORS: RefCell<Vec<HCURSOR>> = const { RefCell::new(Vec::new()) };
}

/// The cursor for `cell`, if it was made.
fn cursor_for(cell: u16) -> Option<HCURSOR> {
    CURSORS.with_borrow(|v| {
        v.get(usize::from(cell).checked_sub(1)?)
            .copied()
            .filter(|c| !c.is_null())
    })
}

/// A cursor from BGRA pixels, top-down, `side × side`, with its alpha: a
/// 32-bit colour bitmap and an all-opaque AND mask, as a modern alpha cursor
/// is. Null when GDI refuses. The system copies both bitmaps, so they go.
unsafe fn make_cursor(bgra: &[u8], side: u32, hot: (u32, u32)) -> HCURSOR {
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side as i32,
            biHeight: -(side as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color = CreateDIBSection(
            std::ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        let len = (side * side * 4) as usize;
        if color.is_null() || bits.is_null() || bgra.len() < len {
            if !color.is_null() {
                DeleteObject(color);
            }
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), len);
        // 1 bpp, each row padded to a WORD: all zero, so every pixel is opaque
        // and the colour bitmap's alpha decides.
        let mask_bits = vec![0u8; (side.div_ceil(16) * 2 * side) as usize];
        let mask = CreateBitmap(side as i32, side as i32, 1, 1, mask_bits.as_ptr().cast());
        let info = ICONINFO {
            fIcon: 0,
            xHotspot: hot.0,
            yHotspot: hot.1,
            hbmMask: mask,
            hbmColor: color,
        };
        let cursor = if mask.is_null() {
            std::ptr::null_mut()
        } else {
            CreateIconIndirect(&info)
        };
        DeleteObject(color);
        if !mask.is_null() {
            DeleteObject(mask);
        }
        cursor
    }
}

/// The cell under the pointer now, window-relative. `WM_SETCURSOR` comes
/// before the move's `WM_MOUSEMOVE`, so the painted cell may be the last one.
unsafe fn pointer_cell(hwnd: HWND) -> Option<u16> {
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 || ScreenToClient(hwnd, &mut pt) == 0 {
            return None;
        }
        cell_at(pt.x, pt.y)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn painted() -> Option<u16> {
    match VALUE.load(Ordering::Acquire) {
        0 => None,
        v => Some(v as u16),
    }
}

pub(super) fn run(seconds: u64) -> anyhow::Result<()> {
    unsafe {
        // Physical pixels, the capture's own: the pad and the marker must
        // land where the viewer aims and reads.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            anyhow::bail!("GetMonitorInfoW failed for the primary monitor");
        }
        let r: RECT = info.rcMonitor;
        let (mon_w, mon_h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let (x, y, w, h) = window_rect(r.left, r.top, mon_w, mon_h);

        let made: Vec<HCURSOR> = (1..=CELLS)
            .map(|cell| make_cursor(&cell_cursor(cell), CURSOR_W, CURSOR_HOT))
            .collect();
        let missing = made.iter().filter(|c| c.is_null()).count();
        CURSORS.set(made);

        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("RoomlerProbeTarget");
        let title = wide("Roomler L4 probe target");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            anyhow::bail!("RegisterClassExW failed");
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            w as i32,
            h as i32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null::<c_void>(),
        );
        if hwnd.is_null() {
            anyhow::bail!("CreateWindowExW failed");
        }
        SetTimer(hwnd, TOPMOST_TIMER, TOPMOST_MS, None);
        let close_ms = close_after(seconds).as_millis();
        SetTimer(
            hwnd,
            CLOSE_TIMER,
            close_ms.min(u128::from(u32::MAX)) as u32,
            None,
        );
        println!(
            "{}",
            placement_line((x, y, w, h), (mon_w, mon_h), "primary monitor", seconds)
        );
        if missing == 0 {
            println!("probe-target: each cell shows its own cursor (N5)");
        } else {
            println!(
                "probe-target: WARNING {missing} of the cells' cursors could not be made, so the \
                 cursor's path reads nothing on those cells (N5)"
            );
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for cursor in CURSORS.take() {
            if !cursor.is_null() {
                DestroyCursor(cursor);
            }
        }
    }
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            // Window-relative, signed 16-bit each (GET_X_LPARAM / GET_Y_LPARAM).
            let x = (lparam & 0xFFFF) as u16 as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            if let Some(cell) = repaint_for(painted(), x, y) {
                VALUE.store(u32::from(cell), Ordering::Release);
                unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                if let Some(cursor) = cursor_for(cell) {
                    unsafe { SetCursor(cursor) };
                }
            }
            0
        }
        // N5 — the cell's own cursor over the pad, and over the marker area
        // the cell the marker shows.
        WM_SETCURSOR if (lparam & 0xFFFF) as u32 == HTCLIENT => {
            match unsafe { pointer_cell(hwnd) }
                .or_else(painted)
                .and_then(cursor_for)
            {
                Some(cursor) => {
                    unsafe { SetCursor(cursor) };
                    1
                }
                None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_PAINT => {
            let px = render(painted());
            unsafe {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: WIDTH as i32,
                    // Negative: a top-down bitmap, as `render` lays it out.
                    biHeight: -(HEIGHT as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                };
                SetDIBitsToDevice(
                    hdc,
                    0,
                    0,
                    WIDTH,
                    HEIGHT,
                    0,
                    0,
                    0,
                    HEIGHT,
                    px.as_ptr().cast(),
                    &bmi,
                    DIB_RGB_COLORS,
                );
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_TIMER => {
            unsafe {
                if wparam == TOPMOST_TIMER {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                } else if wparam == CLOSE_TIMER {
                    DestroyWindow(hwnd);
                }
            }
            0
        }
        // A click must not take focus from whatever the person was using.
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_RBUTTONUP => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe_target::cursor_cell;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDIBits, ReleaseDC};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetIconInfo;

    /// N5 — each cell's cursor, made as the window makes it, reads back
    /// through GetIconInfo and GetDIBits (what the capture's cursor tracker
    /// reads, `capture::cursor`) as that cell, with its hotspot.
    #[test]
    fn each_cells_cursor_reads_back_as_its_cell() {
        unsafe {
            for cell in 1..=CELLS {
                let cursor = make_cursor(&cell_cursor(cell), CURSOR_W, CURSOR_HOT);
                assert!(!cursor.is_null(), "cell {cell}: CreateIconIndirect");
                let mut info: ICONINFO = std::mem::zeroed();
                assert_ne!(
                    GetIconInfo(cursor, &mut info),
                    0,
                    "cell {cell}: GetIconInfo"
                );
                assert_eq!((info.xHotspot, info.yHotspot), CURSOR_HOT);
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: CURSOR_W as i32,
                    biHeight: -(CURSOR_W as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                };
                let mut px = vec![0u8; (CURSOR_W * CURSOR_W * 4) as usize];
                let dc = GetDC(std::ptr::null_mut());
                let rows = GetDIBits(
                    dc,
                    info.hbmColor,
                    0,
                    CURSOR_W,
                    px.as_mut_ptr().cast(),
                    &mut bmi,
                    DIB_RGB_COLORS,
                );
                ReleaseDC(std::ptr::null_mut(), dc);
                DeleteObject(info.hbmColor);
                DeleteObject(info.hbmMask);
                DestroyCursor(cursor);
                assert_eq!(rows, CURSOR_W as i32, "cell {cell}: GetDIBits");
                assert_eq!(cursor_cell(&px, CURSOR_W, CURSOR_W), Some(cell));
            }
        }
    }
}
