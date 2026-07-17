//! The captured input-event stream.
//!
//! This is the raw signal that drives the auto-zoom engine and cursor
//! smoothing. It is recorded natively per-OS but stored in this shared,
//! platform-neutral shape alongside the raw video.

use serde::{Deserialize, Serialize};

use crate::geom::Point;

/// Which mouse button an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// A single timestamped input sample in source-pixel space.
///
/// `t` is seconds from the start of the recording. (Not `Copy` — `KeyDown`
/// carries an owned key name.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// Cursor moved to `pos` at time `t`.
    Move { t: f64, pos: Point },
    /// A mouse button went down at `pos`.
    MouseDown {
        t: f64,
        pos: Point,
        button: MouseButton,
    },
    /// A mouse button went up.
    MouseUp {
        t: f64,
        pos: Point,
        button: MouseButton,
    },
    /// A scroll gesture; `dy` positive = scroll up.
    Scroll { t: f64, pos: Point, dy: f64 },
    /// A key was pressed. `key` is a platform-neutral name (e.g. "Enter").
    KeyDown { t: f64, key: String },
}

impl InputEvent {
    /// Timestamp in seconds from recording start.
    pub fn time(&self) -> f64 {
        match self {
            InputEvent::Move { t, .. }
            | InputEvent::MouseDown { t, .. }
            | InputEvent::MouseUp { t, .. }
            | InputEvent::Scroll { t, .. }
            | InputEvent::KeyDown { t, .. } => *t,
        }
    }

    /// Cursor position at this event, if it carries one.
    pub fn position(&self) -> Option<Point> {
        match self {
            InputEvent::Move { pos, .. }
            | InputEvent::MouseDown { pos, .. }
            | InputEvent::MouseUp { pos, .. }
            | InputEvent::Scroll { pos, .. } => Some(*pos),
            InputEvent::KeyDown { .. } => None,
        }
    }

    pub fn is_click(&self) -> bool {
        matches!(self, InputEvent::MouseDown { .. })
    }
}

/// The full recorded event stream plus the capture resolution it was sampled
/// against (so positions can be validated / rescaled).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventStream {
    /// Source capture width in pixels.
    pub source_width: u32,
    /// Source capture height in pixels.
    pub source_height: u32,
    /// Total recording duration in seconds.
    pub duration: f64,
    /// Events in ascending time order.
    pub events: Vec<InputEvent>,
}

impl EventStream {
    pub fn new(source_width: u32, source_height: u32, duration: f64) -> Self {
        Self {
            source_width,
            source_height,
            duration,
            events: Vec::new(),
        }
    }

    /// Ensure events are sorted by time (capture threads may interleave).
    pub fn sort(&mut self) {
        self.events
            .sort_by(|a, b| a.time().partial_cmp(&b.time()).unwrap_or(std::cmp::Ordering::Equal));
    }

    /// All click (mouse-down) events.
    pub fn clicks(&self) -> impl Iterator<Item = &InputEvent> {
        self.events.iter().filter(|e| e.is_click())
    }
}
