// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomlerd probe-target` on Windows: the window only. The geometry, the
//! pixels and what a move repaints are the contract's (`super`).

use super::{HEIGHT, WIDTH, close_after, placement_line, render, repaint_for, window_rect};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, GetMonitorInfoW,
    InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT,
    SetDIBitsToDevice,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_TOPMOST,
    IDC_ARROW, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage, RegisterClassExW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetTimer, SetWindowPos, TranslateMessage, WM_DESTROY, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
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

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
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
            }
            0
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
