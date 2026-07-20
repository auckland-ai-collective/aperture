//! macOS monitor + window enumeration (CoreGraphics).
//!
//! Mirrors `screens_win.rs`. Two coordinate systems matter here and mixing them
//! up is the classic Retina bug:
//!
//! * CoreGraphics reports display and window geometry in **logical points**
//!   (e.g. 1512×982 on a 14" MacBook Pro).
//! * avfoundation captures in **physical pixels** (3024×1964 — 2× on Retina).
//!
//! Everything this module returns is in *logical points*, matching what the UI
//! shows and what `CGEvent` cursor samples use. [`display_scale`] is the bridge
//! to pixel space; the ffmpeg grabber and the event stream both apply it.

use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::display::{CGDisplay, CGRect};
use core_graphics::window::{
    copy_window_info, kCGWindowBounds, kCGWindowLayer, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly, kCGWindowName, kCGWindowNumber, kCGWindowOwnerName,
    kCGNullWindowID,
};

use aperture_core::Rect;

use crate::screens::{MonitorInfo, WindowInfo};

fn rect_from_cg(r: CGRect) -> Rect {
    Rect::new(
        r.origin.x,
        r.origin.y,
        r.size.width,
        r.size.height,
    )
}

/// Backing scale of the display containing `point` (2.0 on Retina, 1.0 else).
///
/// avfoundation hands us physical pixels while CoreGraphics reports points, so
/// this factor converts one to the other. Falls back to the main display, then
/// to 1.0, so a lookup failure degrades to "assume non-Retina" rather than
/// panicking mid-recording.
pub fn display_scale_at(x: f64, y: f64) -> f64 {
    for id in CGDisplay::active_displays().unwrap_or_default() {
        let d = CGDisplay::new(id);
        let b = d.bounds();
        if x >= b.origin.x
            && x < b.origin.x + b.size.width
            && y >= b.origin.y
            && y < b.origin.y + b.size.height
        {
            return scale_of(&d);
        }
    }
    display_scale()
}

/// Backing scale of the main display.
pub fn display_scale() -> f64 {
    scale_of(&CGDisplay::main())
}

/// Physical pixels per logical point for `d`.
///
/// Deliberately *not* `CGDisplay::pixels_wide()`: that call is the deprecated
/// `CGDisplayPixelsWide`, which returns the width in **points** on Retina — so
/// it yields 1.0 on every modern Mac and silently defeats the whole conversion.
/// The display mode's `pixel_width` is the real backing-store width.
fn scale_of(d: &CGDisplay) -> f64 {
    let logical = d.bounds().size.width;
    if logical > 0.0 {
        if let Some(mode) = d.display_mode() {
            let s = mode.pixel_width() as f64 / logical;
            if s > 0.0 {
                return s;
            }
        }
    }
    1.0
}

/// Enumerate active displays, in CoreGraphics order.
///
/// The index is meaningful: it is also the ordinal avfoundation uses for its
/// `Capture screen N` devices, which is how [`crate::ffmpeg`] maps a chosen
/// monitor onto a grabber input.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let ids = match CGDisplay::active_displays() {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!("CGGetActiveDisplayList failed ({e:?}); no monitors enumerated");
            return Vec::new();
        }
    };

    ids.into_iter()
        .enumerate()
        .map(|(i, id)| {
            let d = CGDisplay::new(id);
            let primary = d.is_main();
            MonitorInfo {
                index: i,
                name: if primary {
                    format!("Monitor {} (primary)", i + 1)
                } else {
                    format!("Monitor {}", i + 1)
                },
                bounds: rect_from_cg(d.bounds()),
                primary,
            }
        })
        .collect()
}

fn dict_number(dict: &CFDictionary<CFType, CFType>, key: CFString) -> Option<i64> {
    let v = dict.find(&key.as_CFType())?;
    v.downcast::<CFNumber>()?.to_i64()
}

fn dict_string(dict: &CFDictionary<CFType, CFType>, key: CFString) -> Option<String> {
    let v = dict.find(&key.as_CFType())?;
    Some(v.downcast::<CFString>()?.to_string())
}

/// Enumerate visible, titled top-level windows.
///
/// Note on permissions: `kCGWindowName` is gated behind Screen Recording
/// consent. Without it macOS returns every window's title as empty, so we fall
/// back to the owning application's name (always readable) to keep the picker
/// usable rather than showing a list of blanks.
pub fn list_windows() -> Vec<WindowInfo> {
    let Some(info) = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        tracing::warn!("CGWindowListCopyWindowInfo returned nothing");
        return Vec::new();
    };

    let mut windows = Vec::new();
    for i in 0..info.len() {
        let Some(item) = info.get(i) else { continue };
        // The array is untyped (`CFArray<*const c_void>`); each element is a
        // window-description dictionary.
        let dict: CFDictionary<CFType, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(*item as *const _) };

        // Layer 0 is the normal application window layer; anything else is a
        // menu, dock tile, overlay or system chrome we don't want to offer.
        if dict_number(&dict, unsafe { CFString::wrap_under_get_rule(kCGWindowLayer) }) != Some(0) {
            continue;
        }

        let number = dict_number(&dict, unsafe { CFString::wrap_under_get_rule(kCGWindowNumber) })
            .unwrap_or(0);
        let name = dict_string(&dict, unsafe { CFString::wrap_under_get_rule(kCGWindowName) })
            .unwrap_or_default();
        let owner = dict_string(&dict, unsafe {
            CFString::wrap_under_get_rule(kCGWindowOwnerName)
        })
        .unwrap_or_default();

        // Prefer the window title; fall back to the app name (see doc comment).
        let title = match (name.trim().is_empty(), owner.trim().is_empty()) {
            (false, false) => format!("{owner} — {name}"),
            (true, false) => owner.clone(),
            (false, true) => name.clone(),
            (true, true) => continue,
        };

        // `downcast` is only available for the untyped `CFDictionary`; re-wrap
        // it as a keyed dictionary so `dict_number` can read the bounds.
        let Some(raw_bounds) = dict
            .find(&unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) }.as_CFType())
            .and_then(|v| v.downcast::<CFDictionary>())
        else {
            continue;
        };
        let bounds_dict: CFDictionary<CFType, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(raw_bounds.as_concrete_TypeRef()) };
        let num = |k: &str| -> f64 {
            dict_number(&bounds_dict, CFString::new(k)).unwrap_or(0) as f64
        };
        let bounds = Rect::new(num("X"), num("Y"), num("Width"), num("Height"));

        // Skip degenerate windows, matching the Windows backend's threshold.
        if bounds.width < 40.0 || bounds.height < 40.0 {
            continue;
        }

        windows.push(WindowInfo {
            handle: number as isize,
            title,
            bounds,
        });
    }
    windows
}

/// On-screen bounds (logical points) of the window whose title matches exactly.
///
/// avfoundation cannot target a window directly, so window capture is
/// implemented as a full-screen grab cropped to these bounds; the caller needs
/// the geometry up front. See [`crate::ffmpeg`].
pub fn window_bounds(title: &str) -> Option<Rect> {
    list_windows()
        .into_iter()
        .find(|w| w.title == title)
        .map(|w| w.bounds)
}
