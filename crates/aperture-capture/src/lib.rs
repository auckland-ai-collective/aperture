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
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use aperture_core::{EventStream, InputEvent, SourceClip};
use serde::Serialize;

pub mod audio;
pub mod ffmpeg;
pub mod screens;
pub mod splice;
pub use audio::{
    default_input_device, list_input_devices, system_audio_available, AudioRecorder, AudioSettings,
    AudioTrackReport, LevelMeter,
};
pub use ffmpeg::{grab_thumbnail, probe_source, CaptureTarget, ScreenCapture};
pub use screens::{MonitorInfo, WindowInfo};
pub use splice::{remap_events, splice_out_pauses};

/// Schema version for `telemetry.json`.
pub const TELEMETRY_SCHEMA: u32 = 1;

/// Everything we measure about a recording so the three streams can be checked
/// for alignment after the fact. Written to `telemetry.json` beside the video.
#[derive(Debug, Clone, Serialize)]
pub struct RecordingTelemetry {
    pub schema: u32,
    /// Unix epoch (ms) when the recording started.
    pub started_wall_ms: u64,
    /// Total wall-clock length of the session (monotonic), seconds.
    pub total_wall_secs: f64,
    /// Measured start offsets of each stream from the recording origin (ms).
    pub starts: StreamStarts,
    pub video: VideoReport,
    pub events: EventsReport,
    pub audio: Vec<AudioTrackReport>,
    /// Cross-stream drift, computed from the measured durations.
    pub drift: DriftReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamStarts {
    /// Offset (ms) from origin to when event capture began.
    pub events_ms: f64,
    /// Offset (ms) from origin to when the ffmpeg grabber was spawned.
    pub screen_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoReport {
    pub duration: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventsReport {
    pub count: usize,
    pub clicks: usize,
    pub moves: usize,
    /// Keystrokes captured (category only — never the characters typed).
    pub keys: usize,
    pub first_t: f64,
    pub last_t: f64,
    /// Duration the event stream was clamped to (= video duration).
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DriftReport {
    /// Per audio track: `audio.duration - video.duration` (s; +ve = audio longer).
    pub audio_vs_video_secs: Vec<f64>,
    /// `events.last_t - video.duration` (s).
    pub events_vs_video_secs: f64,
}

fn event_time(e: &InputEvent) -> f64 {
    match e {
        InputEvent::Move { t, .. }
        | InputEvent::MouseDown { t, .. }
        | InputEvent::MouseUp { t, .. }
        | InputEvent::Scroll { t, .. }
        | InputEvent::KeyDown { t, .. } => *t,
    }
}

#[cfg(windows)]
#[path = "events_win.rs"]
mod events_impl;

#[cfg(target_os = "macos")]
#[path = "events_mac.rs"]
mod events_impl;

#[cfg(not(any(windows, target_os = "macos")))]
#[path = "events_stub.rs"]
mod events_impl;

#[cfg(windows)]
#[path = "screens_win.rs"]
pub(crate) mod screens_impl;

#[cfg(target_os = "macos")]
#[path = "screens_mac.rs"]
pub(crate) mod screens_impl;

#[cfg(not(any(windows, target_os = "macos")))]
#[path = "screens_stub.rs"]
pub(crate) mod screens_impl;

pub use events_impl::EventCapture;
pub use screens_impl::{list_monitors, list_windows};

/// A live recording: screen video + input events (+ optional audio) captured
/// together, with timing telemetry for later sync review.
pub struct RecordingSession {
    screen: ScreenCapture,
    events: EventCapture,
    audio: Option<AudioRecorder>,
    video_path: PathBuf,
    events_path: PathBuf,
    // Timing telemetry, measured from a single monotonic origin.
    origin: Instant,
    started_wall_ms: u64,
    events_start_ms: f64,
    screen_start_ms: f64,
}

impl RecordingSession {
    /// Start recording `target` to `video_path`; the event stream is written
    /// alongside at `events_path` when the session stops. Audio (mic and/or
    /// system) is captured per `audio` into WAV files beside the video. A
    /// `telemetry.json` with cross-stream timing is written on stop.
    pub fn start(
        target: CaptureTarget,
        video_path: impl AsRef<Path>,
        events_path: impl AsRef<Path>,
        fps: f64,
        audio: AudioSettings,
    ) -> Result<Self> {
        // One monotonic origin for every stream's measured start offset.
        let origin = Instant::now();
        let started_wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let video_path = video_path.as_ref().to_path_buf();
        let events_path = events_path.as_ref().to_path_buf();
        // The captured video starts at the target's top-left; offset the event
        // stream by the same origin so clicks line up with the frame.
        let origin_point = match &target {
            CaptureTarget::Region(r) => aperture_core::Point::new(r.x, r.y),
            _ => aperture_core::Point::new(0.0, 0.0),
        };
        // Audio to WAV files beside the video (e.g. `<dir>/mic.wav`).
        let audio = if audio.is_silent() {
            None
        } else {
            let dir = video_path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
            Some(AudioRecorder::start(audio, dir, origin))
        };
        // Start event capture first so we don't miss input during ffmpeg spin-up.
        let events_start_ms = origin.elapsed().as_secs_f64() * 1000.0;
        let events = EventCapture::start(origin_point);
        let screen_start_ms = origin.elapsed().as_secs_f64() * 1000.0;
        let screen = ScreenCapture::start(target, &video_path, fps)?;
        Ok(Self {
            screen,
            events,
            audio,
            video_path,
            events_path,
            origin,
            started_wall_ms,
            events_start_ms,
            screen_start_ms,
        })
    }

    /// Stop all recorders, persist the event stream, write `telemetry.json`, and
    /// return the finished [`SourceClip`] (with `events_path` and any
    /// `audio_paths` populated) plus the [`EventStream`].
    pub fn stop(self) -> Result<(SourceClip, EventStream)> {
        // Stop the screen first to fix the authoritative duration/size.
        let mut source = self.screen.stop()?;
        let stream = self
            .events
            .stop(source.size.width, source.size.height, source.duration);
        let audio = self.audio.map(|a| a.stop()).unwrap_or_default();
        let total_wall_secs = self.origin.elapsed().as_secs_f64();

        std::fs::write(&self.events_path, serde_json::to_string_pretty(&stream)?)?;
        source.events_path = Some(self.events_path.clone());
        source.video_path = self.video_path.clone();
        // Only carry tracks that actually captured audio into the project; a
        // zero-frame track (e.g. loopback with no output) stays in telemetry
        // for diagnosis but must not be muxed into the render.
        source.audio_paths = audio
            .iter()
            .filter(|a| a.frames > 0)
            .map(|a| a.path.clone())
            .collect();

        // Assemble and persist telemetry beside the video (best-effort).
        let telemetry = build_telemetry(
            self.started_wall_ms,
            total_wall_secs,
            StreamStarts {
                events_ms: self.events_start_ms,
                screen_ms: self.screen_start_ms,
            },
            &source,
            &stream,
            audio,
        );
        if let Some(dir) = self.video_path.parent() {
            let path = dir.join("telemetry.json");
            match serde_json::to_string_pretty(&telemetry) {
                Ok(json) => {
                    if let Err(e) = std::fs::write(&path, json) {
                        tracing::warn!("could not write {}: {e}", path.display());
                    }
                }
                Err(e) => tracing::warn!("could not serialize telemetry: {e}"),
            }
        }
        tracing::info!(
            video = telemetry.video.duration,
            events_last_t = telemetry.events.last_t,
            audio_tracks = telemetry.audio.len(),
            events_drift = telemetry.drift.events_vs_video_secs,
            "recording telemetry"
        );

        Ok((source, stream))
    }
}

/// Build the telemetry record from the finished streams.
fn build_telemetry(
    started_wall_ms: u64,
    total_wall_secs: f64,
    starts: StreamStarts,
    source: &SourceClip,
    stream: &EventStream,
    audio: Vec<AudioTrackReport>,
) -> RecordingTelemetry {
    let clicks = stream
        .events
        .iter()
        .filter(|e| matches!(e, InputEvent::MouseDown { .. }))
        .count();
    let moves = stream
        .events
        .iter()
        .filter(|e| matches!(e, InputEvent::Move { .. }))
        .count();
    let keys = stream
        .events
        .iter()
        .filter(|e| matches!(e, InputEvent::KeyDown { .. }))
        .count();
    let first_t = stream.events.first().map(event_time).unwrap_or(0.0);
    let last_t = stream.events.last().map(event_time).unwrap_or(0.0);

    let video = VideoReport {
        duration: source.duration,
        fps: source.fps,
        width: source.size.width,
        height: source.size.height,
    };
    let drift = DriftReport {
        audio_vs_video_secs: audio.iter().map(|a| a.duration - video.duration).collect(),
        events_vs_video_secs: last_t - video.duration,
    };
    RecordingTelemetry {
        schema: TELEMETRY_SCHEMA,
        started_wall_ms,
        total_wall_secs,
        starts,
        video,
        events: EventsReport {
            count: stream.events.len(),
            clicks,
            moves,
            keys,
            first_t,
            last_t,
            duration: stream.duration,
        },
        audio,
        drift,
    }
}
