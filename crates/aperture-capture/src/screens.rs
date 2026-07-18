//! Platform-neutral descriptions of what can be captured: whole monitors and
//! individual top-level windows. The enumeration itself is per-OS (see
//! `screens_win.rs` / `screens_stub.rs`); these types are shared.

use aperture_core::Rect;

/// A physical display.
#[derive(Debug, Clone)]
pub struct MonitorInfo {
    /// 0-based index in enumeration order.
    pub index: usize,
    /// Friendly label, e.g. `"Monitor 1"`.
    pub name: String,
    /// Bounds in virtual-desktop pixels (may be negative for monitors left of
    /// or above the primary).
    pub bounds: Rect,
    pub primary: bool,
}

/// A capturable top-level application window.
#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// Native window handle (as an integer), for future direct capture.
    pub handle: isize,
    /// Window title (what `gdigrab title=` matches).
    pub title: String,
    /// On-screen bounds in virtual-desktop pixels.
    pub bounds: Rect,
}
