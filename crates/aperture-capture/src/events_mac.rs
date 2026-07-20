//! Native macOS input-event capture (CoreGraphics).
//!
//! Mirrors `events_win.rs`: a background thread samples the cursor position and
//! button/key state at ~125 Hz and emits the platform-neutral [`InputEvent`]
//! stream the auto-zoom engine consumes.
//!
//! **Why polling and not a `CGEventTap`.** An event tap is the "proper" macOS
//! input API, but it requires the Accessibility (`AXIsProcessTrusted`) grant —
//! a second, separate, easily-missed System Settings toggle on top of Screen
//! Recording — and it needs a `CFRunLoop` pumped on a dedicated thread. The
//! `CGEventSource*State` family reads the same HID state with **no permission
//! prompt at all**, which means auto-zoom works the first time the user hits
//! record. Accuracy is more than sufficient for zoom framing. A tap backend can
//! replace this behind the same API if we ever need per-event fidelity.
//!
//! **Coordinates.** CoreGraphics reports the cursor in logical points; the
//! recorded video is in physical pixels (2× on Retina). We sample in points and
//! convert once in [`EventCapture::stop`], where the true pixel dimensions of
//! the finished video are known.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aperture_core::{EventStream, InputEvent, MouseButton, Point};
use core_graphics::event::CGEvent;
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

// `CGEventSourceButtonState` / `CGEventSourceKeyState` are not wrapped by the
// `core-graphics` crate, so we bind them directly. Both take a source-state ID
// and return a plain C `bool` (one byte, 0/1 — layout-compatible with Rust's).
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceButtonState(state: CGEventSourceStateID, button: u32) -> bool;
    fn CGEventSourceKeyState(state: CGEventSourceStateID, key: u16) -> bool;
}

/// Combined session state = "what the user is actually doing right now",
/// including input from other processes. This is what we want to observe.
const STATE: CGEventSourceStateID = CGEventSourceStateID::CombinedSessionState;

/// Coarse, **non-sensitive** category for a macOS virtual key code, or `None`
/// for keys we don't treat as typing (modifiers, function keys).
///
/// As on Windows we record only the category — never which character — so the
/// stream signals *that* the user typed and *when* without `events.json` ever
/// becoming a keylog. See `events_win.rs::key_category`.
fn key_category(code: u16) -> Option<&'static str> {
    match code {
        0x33 => Some("backspace"),
        0x30 => Some("tab"),
        0x24 | 0x4C => Some("enter"), // Return, numpad Enter
        0x35 => Some("escape"),
        0x31 => Some("space"),
        0x75 => Some("delete"), // forward delete
        // Arrows, Home/End, PageUp/PageDown.
        0x7B..=0x7E | 0x73 | 0x74 | 0x77 | 0x79 => Some("nav"),
        // ANSI letters, digits and punctuation occupy 0x00–0x2F, minus the
        // specials matched above.
        0x00..=0x2F => Some("char"),
        // Numeric keypad digits and operators.
        0x41..=0x5C => Some("char"),
        _ => None,
    }
}

/// Current cursor position in global logical points.
///
/// Creating a throwaway event is the documented way to read the cursor via
/// CoreGraphics; `CGEventCreate(NULL)` fills it with the current location.
fn cursor_position() -> Option<Point> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let event = CGEvent::new(source).ok()?;
    let p = event.location();
    Some(Point::new(p.x, p.y))
}

pub struct EventCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<InputEvent>>>,
    /// Points-to-pixels factor for the display being captured, sampled at
    /// start so `stop` can convert without re-querying a possibly-changed
    /// display configuration.
    scale: f64,
}

impl EventCapture {
    /// Start capturing input events on a background thread.
    ///
    /// `origin` is the capture area's top-left in logical points; it is
    /// subtracted from each sample so positions are relative to the recorded
    /// frame, keeping the stream aligned for the auto-zoom engine.
    pub fn start(origin: Point) -> Self {
        let scale = crate::screens_impl::display_scale_at(origin.x, origin.y);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();

        let handle = thread::spawn(move || {
            let start = Instant::now();
            let mut events: Vec<InputEvent> = Vec::new();
            let mut last_pos: Option<Point> = None;
            let mut down = [false; 3];
            // CGMouseButton: 0 = left, 1 = right, 2 = center.
            let buttons = [
                (0u32, MouseButton::Left),
                (1u32, MouseButton::Right),
                (2u32, MouseButton::Middle),
            ];
            let keys: Vec<(u16, &'static str)> = (0u16..=0x7E)
                .filter_map(|c| key_category(c).map(|cat| (c, cat)))
                .collect();
            let mut key_down = [false; 128];

            while !stop_thread.load(Ordering::Relaxed) {
                let t = start.elapsed().as_secs_f64();

                let pos = cursor_position()
                    .map(|p| Point::new(p.x - origin.x, p.y - origin.y));
                if let Some(pos) = pos {
                    if last_pos.map(|lp| lp != pos).unwrap_or(true) {
                        events.push(InputEvent::Move { t, pos });
                        last_pos = Some(pos);
                    }
                }

                // Button transitions.
                for (i, (button_id, button)) in buttons.iter().enumerate() {
                    let pressed = unsafe { CGEventSourceButtonState(STATE, *button_id) };
                    if pressed != down[i] {
                        down[i] = pressed;
                        let pos = pos.or(last_pos).unwrap_or(Point::new(0.0, 0.0));
                        events.push(if pressed {
                            InputEvent::MouseDown { t, pos, button: *button }
                        } else {
                            InputEvent::MouseUp { t, pos, button: *button }
                        });
                    }
                }

                // Keyboard transitions — one KeyDown per fresh press, category
                // only (see `key_category`).
                for (code, cat) in &keys {
                    let pressed = unsafe { CGEventSourceKeyState(STATE, *code) };
                    let slot = &mut key_down[*code as usize];
                    if pressed != *slot {
                        *slot = pressed;
                        if pressed {
                            events.push(InputEvent::KeyDown { t, key: cat.to_string() });
                        }
                    }
                }

                thread::sleep(POLL_INTERVAL);
            }
            events
        });

        Self {
            stop,
            handle: Some(handle),
            scale,
        }
    }

    /// Stop capture and assemble the recorded [`EventStream`].
    ///
    /// Samples were taken in logical points; the video is in physical pixels,
    /// so scale here — otherwise every zoom on a Retina display would frame the
    /// top-left quadrant of the intended target.
    pub fn stop(mut self, source_width: u32, source_height: u32, duration: f64) -> EventStream {
        self.stop.store(true, Ordering::Relaxed);
        let mut events = self
            .handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        if (scale - 1.0).abs() > f64::EPSILON {
            for e in &mut events {
                match e {
                    InputEvent::Move { pos, .. }
                    | InputEvent::MouseDown { pos, .. }
                    | InputEvent::MouseUp { pos, .. } => {
                        pos.x *= scale;
                        pos.y *= scale;
                    }
                    InputEvent::Scroll { .. } | InputEvent::KeyDown { .. } => {}
                }
            }
        }

        // Drop any samples recorded past the video's end.
        events.retain(|e| e.time() <= duration + 0.001);

        let mut stream = EventStream::new(source_width, source_height, duration);
        stream.events = events;
        stream.sort();
        stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorizes_keys_without_leaking_characters() {
        // Typing keys collapse to an opaque category, never a character.
        assert_eq!(key_category(0x00), Some("char")); // 'A'
        assert_eq!(key_category(0x12), Some("char")); // '1'
        assert_eq!(key_category(0x31), Some("space"));
        assert_eq!(key_category(0x24), Some("enter"));
        assert_eq!(key_category(0x7B), Some("nav")); // left arrow
        // Modifiers and function keys are not typing activity.
        assert_eq!(key_category(0x37), None); // Command
        assert_eq!(key_category(0x38), None); // Shift
        assert_eq!(key_category(0x7A), None); // F1
    }

    #[test]
    fn specials_win_over_the_ansi_char_range() {
        // These codes fall inside 0x00..=0x2F but must not be reported as
        // characters, or the "is the user typing" signal gets noisy.
        for (code, expected) in [(0x24u16, "enter"), (0x30, "tab"), (0x31, "space")] {
            assert_eq!(key_category(code), Some(expected), "code {code:#x}");
        }
    }
}
