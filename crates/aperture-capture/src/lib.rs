//! `aperture-capture` — screen + input-event capture.
//!
//! Two independent recorders run concurrently and are joined into a
//! [`RecordingSession`]:
//!
//! * [`ScreenCapture`] — the raw video (ffmpeg grabber for P0).
//! * [`EventCapture`] — the native cursor/click/key stream.
//!
//! The OS-specific pieces sit behind these thin surfaces exactly as the spec's
//! layer table prescribes, so the shared engine above never sees a platform.

use std::path::{Path, PathBuf};

use anyhow::Result;
use aperture_core::{EventStream, SourceClip};

pub mod ffmpeg;
pub mod screens;
pub use ffmpeg::{grab_thumbnail, probe_source, CaptureTarget, ScreenCapture};
pub use screens::{MonitorInfo, WindowInfo};

#[cfg(windows)]
#[path = "events_win.rs"]
mod events_impl;

#[cfg(not(windows))]
#[path = "events_stub.rs"]
mod events_impl;

#[cfg(windows)]
#[path = "screens_win.rs"]
mod screens_impl;

#[cfg(not(windows))]
#[path = "screens_stub.rs"]
mod screens_impl;

pub use events_impl::EventCapture;
pub use screens_impl::{list_monitors, list_windows};

/// A live recording: screen video + input events captured together.
pub struct RecordingSession {
    screen: ScreenCapture,
    events: EventCapture,
    video_path: PathBuf,
    events_path: PathBuf,
}

impl RecordingSession {
    /// Start recording `target` to `video_path`; the event stream is written
    /// alongside at `events_path` when the session stops.
    pub fn start(
        target: CaptureTarget,
        video_path: impl AsRef<Path>,
        events_path: impl AsRef<Path>,
        fps: f64,
    ) -> Result<Self> {
        let video_path = video_path.as_ref().to_path_buf();
        let events_path = events_path.as_ref().to_path_buf();
        // The captured video starts at the target's top-left; offset the event
        // stream by the same origin so clicks line up with the frame.
        let origin = match &target {
            CaptureTarget::Region(r) => aperture_core::Point::new(r.x, r.y),
            _ => aperture_core::Point::new(0.0, 0.0),
        };
        // Start event capture first so we don't miss input during ffmpeg spin-up.
        let events = EventCapture::start(origin);
        let screen = ScreenCapture::start(target, &video_path, fps)?;
        Ok(Self {
            screen,
            events,
            video_path,
            events_path,
        })
    }

    /// Stop both recorders, persist the event stream, and return the finished
    /// [`SourceClip`] (with `events_path` populated) plus the [`EventStream`].
    pub fn stop(self) -> Result<(SourceClip, EventStream)> {
        // Stop the screen first to fix the authoritative duration/size.
        let mut source = self.screen.stop()?;
        let stream = self
            .events
            .stop(source.size.width, source.size.height, source.duration);

        std::fs::write(&self.events_path, serde_json::to_string_pretty(&stream)?)?;
        source.events_path = Some(self.events_path.clone());
        source.video_path = self.video_path.clone();
        Ok((source, stream))
    }
}
