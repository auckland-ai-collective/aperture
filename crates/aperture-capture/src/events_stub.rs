//! Fallback input-event capture for platforms without a native backend yet.
//!
//! On macOS this is where a `CGEvent` tap backend will live (spec B3). Until
//! then it records nothing so the rest of the pipeline still runs.

use aperture_core::{EventStream, Point};

pub struct EventCapture;

impl EventCapture {
    pub fn start(_origin: Point) -> Self {
        tracing::warn!("input-event capture is not implemented on this platform; recording video only");
        EventCapture
    }

    pub fn stop(self, source_width: u32, source_height: u32, duration: f64) -> EventStream {
        EventStream::new(source_width, source_height, duration)
    }
}
