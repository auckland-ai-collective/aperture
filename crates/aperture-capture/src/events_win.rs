//! Native Windows input-event capture.
//!
//! A background thread polls the cursor position and mouse-button state at
//! ~125 Hz and emits a platform-neutral [`InputEvent`] stream timestamped from
//! the moment capture started. This is the signal the auto-zoom engine and
//! cursor smoother consume.
//!
//! Polling (rather than a global `WH_MOUSE_LL` hook) keeps us off the UI
//! thread and avoids a message loop; it is more than accurate enough to drive
//! zoom framing. A low-level hook backend can replace this behind the same API.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aperture_core::{EventStream, InputEvent, MouseButton, Point};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

const VK_LBUTTON: i32 = 0x01;
const VK_RBUTTON: i32 = 0x02;
const VK_MBUTTON: i32 = 0x04;
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

/// Coarse, **non-sensitive** category for a virtual-key code, or `None` for keys
/// we don't treat as typing (modifiers, function keys, mouse buttons, etc.).
///
/// We deliberately record only the category — never which character — so the
/// event stream signals *that* the user typed and *when*, without ever
/// persisting the actual text (passwords, messages, …). That's all the auto-zoom
/// engine needs, and it keeps `events.json` from becoming a keylog.
fn key_category(vk: i32) -> Option<&'static str> {
    match vk {
        0x08 => Some("backspace"),
        0x09 => Some("tab"),
        0x0D => Some("enter"),
        0x1B => Some("escape"),
        0x20 => Some("space"),
        0x2E => Some("delete"),
        0x21..=0x28 => Some("nav"), // PageUp/Down, End, Home, arrows
        0x30..=0x39 => Some("char"), // 0-9
        0x41..=0x5A => Some("char"), // A-Z
        0x60..=0x69 => Some("char"), // numpad 0-9
        0x6A..=0x6F => Some("char"), // numpad operators
        0xBA..=0xC0 => Some("char"), // OEM ;=,-./`
        0xDB..=0xDF => Some("char"), // OEM []\'
        _ => None,
    }
}

pub struct EventCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<InputEvent>>>,
}

impl EventCapture {
    /// Start capturing input events on a background thread.
    ///
    /// `origin` is the capture area's top-left in virtual-desktop pixels; it is
    /// subtracted from each cursor sample so positions are relative to the
    /// recorded video (which starts at that origin), keeping the event stream
    /// aligned with the frame for the auto-zoom engine.
    pub fn start(origin: Point) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();

        let handle = thread::spawn(move || {
            let start = Instant::now();
            let mut events: Vec<InputEvent> = Vec::new();
            let mut last_pos: Option<Point> = None;
            let mut down = [false; 3];
            let buttons = [
                (VK_LBUTTON, MouseButton::Left),
                (VK_RBUTTON, MouseButton::Right),
                (VK_MBUTTON, MouseButton::Middle),
            ];
            // Keys we watch for typing activity, and their down-state, tracked so
            // we emit one KeyDown per press (like the mouse-button transitions).
            let keys: Vec<(i32, &'static str)> =
                (0x08..=0xDF).filter_map(|vk| key_category(vk).map(|c| (vk, c))).collect();
            let mut key_down = [false; 256];

            while !stop_thread.load(Ordering::Relaxed) {
                let t = start.elapsed().as_secs_f64();

                // Cursor position.
                let mut p = POINT::default();
                let pos = unsafe {
                    if GetCursorPos(&mut p).is_ok() {
                        Some(Point::new(p.x as f64 - origin.x, p.y as f64 - origin.y))
                    } else {
                        None
                    }
                };
                if let Some(pos) = pos {
                    if last_pos.map(|lp| lp != pos).unwrap_or(true) {
                        events.push(InputEvent::Move { t, pos });
                        last_pos = Some(pos);
                    }
                }

                // Button transitions.
                for (i, (vk, button)) in buttons.iter().enumerate() {
                    let pressed = unsafe { (GetAsyncKeyState(*vk) as u16 & 0x8000) != 0 };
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

                // Keyboard transitions — one KeyDown per fresh press. We store
                // only the category (see `key_category`), never the character.
                for (vk, cat) in &keys {
                    let pressed = unsafe { (GetAsyncKeyState(*vk) as u16 & 0x8000) != 0 };
                    let slot = &mut key_down[*vk as usize];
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
        }
    }

    /// Stop capture and assemble the recorded [`EventStream`].
    ///
    /// `source` dimensions are stamped onto the stream metadata; `duration` is
    /// the authoritative recording length (from the probed video).
    pub fn stop(mut self, source_width: u32, source_height: u32, duration: f64) -> EventStream {
        self.stop.store(true, Ordering::Relaxed);
        let mut events = self
            .handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        // Drop any samples recorded past the video's end.
        events.retain(|e| e.time() <= duration + 0.001);

        let mut stream = EventStream::new(source_width, source_height, duration);
        stream.events = events;
        stream.sort();
        stream
    }
}
