//! Windows monitor + window enumeration.

use aperture_core::Rect;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};

/// `MONITORINFOF_PRIMARY` (winuser.h) — set in `MONITORINFO::dwFlags` for the
/// primary display. Not re-exported by the `windows` crate here.
const MONITORINFOF_PRIMARY: u32 = 0x0000_0001;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

use crate::screens::{MonitorInfo, WindowInfo};

fn rect_from_win(r: RECT) -> Rect {
    Rect::new(
        r.left as f64,
        r.top as f64,
        (r.right - r.left) as f64,
        (r.bottom - r.top) as f64,
    )
}

/// Enumerate physical monitors in the virtual desktop.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(monitor_proc),
            LPARAM(&mut monitors as *mut _ as isize),
        );
    }
    for (i, m) in monitors.iter_mut().enumerate() {
        m.index = i;
        if m.name.is_empty() {
            m.name = format!("Monitor {}", i + 1);
        }
    }
    monitors
}

unsafe extern "system" fn monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let monitors = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmonitor, &mut info).as_bool() {
        let primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let idx = monitors.len();
        monitors.push(MonitorInfo {
            index: idx,
            name: if primary {
                format!("Monitor {} (primary)", idx + 1)
            } else {
                String::new()
            },
            bounds: rect_from_win(info.rcMonitor),
            primary,
        });
    }
    TRUE
}

/// Enumerate visible, titled top-level application windows.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut windows: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(window_proc), LPARAM(&mut windows as *mut _ as isize));
    }
    windows
}

unsafe extern "system" fn window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let windows = &mut *(lparam.0 as *mut Vec<WindowInfo>);

    if !IsWindowVisible(hwnd).as_bool() {
        return TRUE;
    }
    // Skip tool windows (palettes, tray helpers).
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
        return TRUE;
    }
    if GetWindowTextLengthW(hwnd) == 0 {
        return TRUE;
    }

    let mut buf = [0u16; 512];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len == 0 {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&buf[..len as usize]);

    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return TRUE;
    }
    let bounds = rect_from_win(rect);
    // Skip zero/degenerate windows.
    if bounds.width < 40.0 || bounds.height < 40.0 {
        return TRUE;
    }

    windows.push(WindowInfo {
        handle: hwnd.0 as isize,
        title,
        bounds,
    });
    TRUE
}
