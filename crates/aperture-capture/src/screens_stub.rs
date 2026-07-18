//! Monitor/window enumeration fallback for platforms without a native backend.
//! (macOS: CoreGraphics `CGGetActiveDisplayList` + window list, later.)

use crate::screens::{MonitorInfo, WindowInfo};

pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

pub fn list_windows() -> Vec<WindowInfo> {
    Vec::new()
}
