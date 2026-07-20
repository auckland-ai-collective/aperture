//! Audio capture: microphone + optional system-audio (WASAPI loopback).
//!
//! Everything here is built on [`cpal`], so device enumeration, the live input
//! meter, and the recorders all speak the same device abstraction — the name a
//! user picks in the selector is the exact name we open a stream on.
//!
//! cpal's [`Stream`](cpal::Stream) is `!Send`, so each stream is owned by the
//! thread that created it: the meter and recorder each run a small thread that
//! builds its stream, keeps it alive, and tears it down on stop. That keeps the
//! public handles ([`LevelMeter`], [`AudioRecorder`]) `Send`, so the GUI can
//! hold them in app state and the recorder can live inside a `RecordingSession`.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use serde::Serialize;

/// What audio to capture alongside the screen.
#[derive(Debug, Clone, Default)]
pub struct AudioSettings {
    /// Microphone input device name to record, or `None` for no mic.
    pub mic: Option<String>,
    /// Capture the system/desktop audio (default output device, loopback).
    pub system_audio: bool,
}

impl AudioSettings {
    /// True when nothing at all is requested (recording stays silent).
    pub fn is_silent(&self) -> bool {
        self.mic.is_none() && !self.system_audio
    }
}

/// List the names of available microphone (input) devices.
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut names = Vec::new();
    if let Ok(devices) = host.input_devices() {
        for d in devices {
            if let Ok(name) = d.name() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

/// The default microphone's name, if any (used to preselect the picker).
pub fn default_input_device() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|d| d.name().ok())
}

/// Whether system-audio (loopback) capture is available on this machine.
///
/// The loopback trick below — opening an *input* stream on an *output* device —
/// is a WASAPI feature. CoreAudio has no equivalent: capturing desktop sound on
/// macOS needs either a virtual output device (BlackHole, Loopback) or a
/// ScreenCaptureKit audio tap, neither of which is wired up yet. Reporting
/// `false` here is what makes the UI tell the truth: the front-ends use this to
/// disable the "capture desktop sound" toggle and show a warning, instead of
/// silently recording nothing.
pub fn system_audio_available() -> bool {
    if cfg!(target_os = "macos") {
        return false;
    }
    cpal::default_host().default_output_device().is_some()
}

// ---- level meter ---------------------------------------------------------

/// A live input-level meter for the pre-recording "test your mic" panel.
///
/// Reads [`level`](Self::level) each UI frame for the most recent peak in
/// `0.0..=1.0`. Drop the meter to stop metering and free the device.
pub struct LevelMeter {
    level: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LevelMeter {
    /// Start metering `mic` (by device name), or the default input if `None`.
    pub fn start(mic: Option<String>) -> Self {
        let level = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (l2, s2) = (level.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            // Build & keep the stream alive here; on failure the meter just
            // reports silence (level stays 0) rather than crashing the UI.
            let stream = match build_input_device(mic.as_deref())
                .and_then(|(dev, cfg, fmt)| build_meter_stream(&dev, &cfg, fmt, l2.clone()))
            {
                Ok(s) => match s.play() {
                    Ok(()) => Some(s),
                    Err(e) => {
                        tracing::warn!("audio meter play failed: {e}");
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!("audio meter unavailable: {e:#}");
                    None
                }
            };
            while !s2.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(30));
            }
            drop(stream);
        });
        Self {
            level,
            stop,
            handle: Some(handle),
        }
    }

    /// Most recent peak level in `0.0..=1.0`.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

impl Drop for LevelMeter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---- recorder ------------------------------------------------------------

type Writer = hound::WavWriter<BufWriter<File>>;

/// Telemetry for one captured audio track — enough to check its true length
/// (from the finalized WAV header) against the video and events.
#[derive(Debug, Clone, Serialize)]
pub struct AudioTrackReport {
    /// `"mic"` or `"system"`.
    pub kind: String,
    /// Path to the WAV file.
    pub path: PathBuf,
    pub sample_rate: u32,
    pub channels: u16,
    /// Sample frames per channel actually written.
    pub frames: u32,
    /// True track length in seconds (`frames / sample_rate`).
    pub duration: f64,
    /// Milliseconds from the recording's start monotonic clock to when this
    /// track's stream began playing — the measured audio start offset.
    pub start_offset_ms: f64,
    /// Silence (ms) prepended to the WAV to cancel `start_offset_ms`, so the
    /// file's t=0 is the recording origin. See [`align_track_to_origin`].
    pub lead_silence_ms: f64,
}

impl AudioTrackReport {
    /// Just the WAV paths, for populating `SourceClip::audio_paths`.
    pub fn paths(reports: &[AudioTrackReport]) -> Vec<PathBuf> {
        reports.iter().map(|r| r.path.clone()).collect()
    }
}

/// Records the selected mic and/or system audio to WAV files for the duration
/// of a recording. Call [`stop`](Self::stop) to finalize and get per-track
/// [reports](AudioTrackReport).
pub struct AudioRecorder {
    stop: Arc<AtomicBool>,
    produced: Arc<Mutex<Vec<AudioTrackReport>>>,
    handle: Option<JoinHandle<()>>,
}

impl AudioRecorder {
    /// Start capturing per `settings` into `dir` (`mic.wav` / `system.wav`).
    /// `origin` is the recording's monotonic start, so each track's measured
    /// start offset is comparable with the other streams.
    ///
    /// Audio is best-effort: if a device can't be opened the recording simply
    /// proceeds without that track (screen capture is the source of truth).
    pub fn start(settings: AudioSettings, dir: impl AsRef<Path>, origin: Instant) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let produced = Arc::new(Mutex::new(Vec::new()));
        let (s2, p2) = (stop.clone(), produced.clone());

        let handle = std::thread::spawn(move || {
            // Streams and their writers are all owned by this thread. We track
            // each track's (kind, path) so we can read its WAV back at the end.
            let mut streams: Vec<cpal::Stream> = Vec::new();
            let mut writers: Vec<Arc<Mutex<Option<Writer>>>> = Vec::new();
            let mut tracks: Vec<(&'static str, PathBuf)> = Vec::new();

            if let Some(mic) = settings.mic.as_deref() {
                let path = dir.join("mic.wav");
                match open_track(build_input_device(Some(mic)), &path) {
                    Ok((stream, writer)) => {
                        streams.push(stream);
                        writers.push(writer);
                        tracks.push(("mic", path));
                    }
                    Err(e) => tracing::warn!("mic capture unavailable: {e:#}"),
                }
            }
            if settings.system_audio {
                let path = dir.join("system.wav");
                match open_track(build_loopback_device(), &path) {
                    Ok((stream, writer)) => {
                        streams.push(stream);
                        writers.push(writer);
                        tracks.push(("system", path));
                    }
                    Err(e) => tracing::warn!("system-audio capture unavailable: {e:#}"),
                }
            }

            for s in &streams {
                if let Err(e) = s.play() {
                    tracing::warn!("audio stream play failed: {e}");
                }
            }
            // Measured offset from the recording origin to first playback.
            let start_offset_ms = origin.elapsed().as_secs_f64() * 1000.0;

            while !s2.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            // Stop capture first, then flush the WAV headers.
            drop(streams);
            for w in &writers {
                if let Some(writer) = w.lock().unwrap().take() {
                    let _ = writer.finalize();
                }
            }
            // Align each track to the recording origin *before* measuring it,
            // so the reported duration is the one the renderer will actually
            // mux (see `align_track_to_origin`).
            let mut reports = Vec::new();
            for (kind, path) in tracks {
                let lead = match align_track_to_origin(&path, start_offset_ms) {
                    Ok(ms) => ms,
                    Err(e) => {
                        tracing::warn!(
                            "could not origin-align {}: {e:#}; audio will lead video by {start_offset_ms:.0}ms",
                            path.display()
                        );
                        0.0
                    }
                };
                reports.push(track_report(kind, path, start_offset_ms, lead));
            }
            *p2.lock().unwrap() = reports;
        });

        Self {
            stop,
            produced,
            handle: Some(handle),
        }
    }

    /// Stop recording, finalize the WAV files, and return per-track reports.
    pub fn stop(mut self) -> Vec<AudioTrackReport> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        std::mem::take(&mut *self.produced.lock().unwrap())
    }
}

/// Prepend `offset_ms` of silence to `path` so the file's first sample is the
/// recording origin. Returns the silence actually written, in ms.
///
/// Opening a capture device takes real time (~145 ms for CoreAudio on an M-series
/// Mac), so a track's first sample corresponds to `start_offset_ms` *after* the
/// video's first frame. The renderer muxes every audio input from t=0 and has
/// no offset to work with — `SourceClip` carries paths only — so without this
/// the whole track plays that much early. Audio leading video is the more
/// perceptible direction (detectable around 45 ms), and a ~145 ms lead is
/// plainly audible as narration landing before the click it describes.
///
/// Padding the file, rather than delaying at render time, keeps the fix in one
/// place for every front-end (CLI, GUI, MCP) and leaves the WAV correct for any
/// other consumer. `start_offset_ms` stays in telemetry as the measured device
/// latency; `lead_silence_ms` records what was done about it.
fn align_track_to_origin(path: &Path, offset_ms: f64) -> anyhow::Result<f64> {
    use anyhow::Context;

    let reader = hound::WavReader::open(path)
        .with_context(|| format!("reopening {}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return Ok(0.0);
    }
    // Sub-millisecond offsets are below any perceptual threshold and not worth
    // rewriting the file for.
    let frames = ((offset_ms / 1000.0) * spec.sample_rate as f64).round() as i64;
    if frames <= 0 {
        return Ok(0.0);
    }

    let samples: Vec<f32> = reader
        .into_samples::<f32>()
        .collect::<Result<_, _>>()
        .with_context(|| format!("reading samples from {}", path.display()))?;

    // Write beside the original, then swap, so a failure part-way through never
    // leaves a truncated recording in place of a good one.
    let tmp = path.with_extension("aligning.wav");
    {
        let mut writer = hound::WavWriter::create(&tmp, spec)
            .with_context(|| format!("creating {}", tmp.display()))?;
        for _ in 0..(frames * spec.channels as i64) {
            writer.write_sample(0.0f32)?;
        }
        for s in samples {
            writer.write_sample(s)?;
        }
        writer.finalize()?;
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("replacing {} with the aligned track", path.display()))?;

    Ok(frames as f64 * 1000.0 / spec.sample_rate as f64)
}

/// Read a finalized WAV back for its spec and length; degrade gracefully to a
/// zero-length report if it can't be reopened.
fn track_report(
    kind: &str,
    path: PathBuf,
    start_offset_ms: f64,
    lead_silence_ms: f64,
) -> AudioTrackReport {
    let (sample_rate, channels, frames) = match hound::WavReader::open(&path) {
        Ok(r) => {
            let spec = r.spec();
            // hound's `duration()` is sample frames per channel.
            (spec.sample_rate, spec.channels, r.duration())
        }
        Err(e) => {
            tracing::warn!("could not reopen {} for telemetry: {e}", path.display());
            (0, 0, 0)
        }
    };
    let duration = if sample_rate > 0 {
        frames as f64 / sample_rate as f64
    } else {
        0.0
    };
    AudioTrackReport {
        kind: kind.to_string(),
        path,
        sample_rate,
        channels,
        frames,
        duration,
        start_offset_ms,
        lead_silence_ms,
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        // If dropped without stop(), still tear the thread down cleanly.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---- cpal plumbing -------------------------------------------------------

/// Resolve a microphone by name (or the default input) into a device + config.
fn build_input_device(
    name: Option<&str>,
) -> Result<(cpal::Device, cpal::StreamConfig, SampleFormat)> {
    let host = cpal::default_host();
    let device = match name {
        Some(want) => host
            .input_devices()
            .context("no input devices")?
            .find(|d| d.name().map(|n| n == want).unwrap_or(false))
            .or_else(|| host.default_input_device())
            .context("no matching or default input device")?,
        None => host
            .default_input_device()
            .context("no default input device")?,
    };
    let supported = device
        .default_input_config()
        .context("no default input config")?;
    let fmt = supported.sample_format();
    Ok((device, supported.into(), fmt))
}

/// Resolve the default output device for loopback capture (system audio).
fn build_loopback_device() -> Result<(cpal::Device, cpal::StreamConfig, SampleFormat)> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no default output device for loopback")?;
    // For WASAPI loopback we open an *input* stream on the render endpoint using
    // its output format.
    let supported = device
        .default_output_config()
        .context("no default output config")?;
    let fmt = supported.sample_format();
    Ok((device, supported.into(), fmt))
}

/// Create a WAV writer + capture stream for one track. Errors bubble up so the
/// caller can drop just this track and keep recording the others.
fn open_track(
    device: Result<(cpal::Device, cpal::StreamConfig, SampleFormat)>,
    path: &Path,
) -> Result<(cpal::Stream, Arc<Mutex<Option<Writer>>>)> {
    let (device, config, fmt) = device?;
    let spec = hound::WavSpec {
        channels: config.channels,
        sample_rate: config.sample_rate.0,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("creating {}", path.display()))?;
    let writer = Arc::new(Mutex::new(Some(writer)));
    let stream = build_capture_stream(&device, &config, fmt, writer.clone())?;
    Ok((stream, writer))
}

fn err_fn(e: cpal::StreamError) {
    tracing::warn!("audio stream error: {e}");
}

/// Build an input stream that writes every sample (converted to f32) to `writer`.
fn build_capture_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    fmt: SampleFormat,
    writer: Arc<Mutex<Option<Writer>>>,
) -> Result<cpal::Stream> {
    let stream = match fmt {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _: &_| write_samples(&writer, data.iter().copied()),
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _: &_| {
                write_samples(&writer, data.iter().map(|s| *s as f32 / 32768.0))
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _: &_| {
                write_samples(&writer, data.iter().map(|s| (*s as f32 - 32768.0) / 32768.0))
            },
            err_fn,
            None,
        ),
        other => bail!("unsupported sample format: {other:?}"),
    }
    .context("building audio capture stream")?;
    Ok(stream)
}

fn write_samples(writer: &Arc<Mutex<Option<Writer>>>, samples: impl Iterator<Item = f32>) {
    if let Ok(mut guard) = writer.lock() {
        if let Some(w) = guard.as_mut() {
            for s in samples {
                let _ = w.write_sample(s);
            }
        }
    }
}

/// Build an input stream that tracks the running peak level into `level`.
fn build_meter_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    fmt: SampleFormat,
    level: Arc<AtomicU32>,
) -> Result<cpal::Stream> {
    let stream = match fmt {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _: &_| update_peak(&level, data.iter().map(|s| s.abs())),
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _: &_| {
                update_peak(&level, data.iter().map(|s| (*s as f32 / 32768.0).abs()))
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _: &_| {
                update_peak(&level, data.iter().map(|s| ((*s as f32 - 32768.0) / 32768.0).abs()))
            },
            err_fn,
            None,
        ),
        other => bail!("unsupported sample format: {other:?}"),
    }
    .context("building audio meter stream")?;
    Ok(stream)
}

fn update_peak(level: &Arc<AtomicU32>, mags: impl Iterator<Item = f32>) {
    let peak = mags.fold(0.0_f32, f32::max).clamp(0.0, 1.0);
    level.store(peak.to_bits(), Ordering::Relaxed);
}
