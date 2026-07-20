//! ffmpeg/ffprobe-backed screen capture and media probing.
//!
//! For P0, screen capture is delegated to ffmpeg's platform grabbers
//! (`gdigrab` on Windows, `avfoundation` on macOS). This gives us a real,
//! hardware-friendly recording today; the native ScreenCaptureKit / WGC
//! backends slot in behind the same [`ScreenCapture`] surface later.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{bail, Context, Result};
use aperture_core::{Rect, Size, SourceClip};

/// What area of the desktop to record.
#[derive(Debug, Clone)]
pub enum CaptureTarget {
    /// The entire (primary) desktop.
    FullScreen,
    /// A sub-region in desktop pixels.
    Region(Rect),
    /// A single window matched by its exact title.
    Window(String),
}

/// A running screen capture. Drop or call [`ScreenCapture::stop`] to finish.
pub struct ScreenCapture {
    child: Child,
    output: PathBuf,
    fps: f64,
}

impl ScreenCapture {
    /// Begin capturing to `output` (an `.mp4`) at `fps`.
    pub fn start(target: CaptureTarget, output: impl AsRef<Path>, fps: f64) -> Result<Self> {
        let output = output.as_ref().to_path_buf();
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .args(["-loglevel", "error"])
            .args(["-framerate", &fps.to_string()]);

        if let Some(filter) = add_grabber(&mut cmd, &target)? {
            cmd.args(["-vf", &filter]);
        }

        cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .arg(&output)
            // We stop the recording by writing "q" to stdin, so keep it open.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());

        let child = cmd
            .spawn()
            .context("failed to launch ffmpeg — is it on PATH?")?;

        Ok(Self { child, output, fps })
    }

    /// Stop the recording gracefully and return the probed source clip.
    pub fn stop(mut self) -> Result<SourceClip> {
        // Ask ffmpeg to quit so it finalizes the container (moov atom).
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        let status = self.child.wait().context("waiting for ffmpeg to exit")?;
        if !status.success() {
            // ffmpeg returns non-zero when told to quit early on some builds;
            // only treat a missing/empty file as a real failure.
            if !self.output.exists() {
                bail!("ffmpeg exited without producing {}", self.output.display());
            }
        }
        probe_source(&self.output, self.fps)
    }
}

/// Configure `cmd`'s input for `target`.
///
/// Returns an optional output filter the caller must apply (`-vf`). Windows'
/// gdigrab can crop at the source, so it never needs one; avfoundation cannot
/// target a sub-region or a window at all, so region/window capture there is a
/// full-display grab plus a `crop` (see [`macos_grabber`]).
fn add_grabber(cmd: &mut Command, target: &CaptureTarget) -> Result<Option<String>> {
    #[cfg(windows)]
    {
        cmd.args(["-f", "gdigrab"]);
        match target {
            CaptureTarget::FullScreen => {
                cmd.args(["-i", "desktop"]);
            }
            CaptureTarget::Region(r) => {
                cmd.args(["-offset_x", &(r.x as i64).to_string()])
                    .args(["-offset_y", &(r.y as i64).to_string()])
                    .args(["-video_size", &format!("{}x{}", r.width as i64, r.height as i64)])
                    .args(["-i", "desktop"]);
            }
            CaptureTarget::Window(title) => {
                cmd.args(["-i", &format!("title={title}")]);
            }
        }
        Ok(None)
    }
    #[cfg(target_os = "macos")]
    {
        macos_grabber(cmd, target)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (cmd, target);
        bail!("screen capture is not supported on this platform yet")
    }
}

/// avfoundation input setup.
///
/// Three macOS-specific things happen here:
///
/// 1. **The screen device index is looked up, never assumed.** avfoundation
///    numbers *all* video devices in one list, so "Capture screen 0" might be
///    index 1, 2 or 5 depending on how many cameras are attached (a Continuity
///    Camera appearing mid-session is enough to shift it). Hardcoding an index
///    is how you end up recording the user's webcam instead of their screen.
/// 2. **The cursor is requested explicitly.** avfoundation omits it by default,
///    which would be fatal for a cursor-following recorder.
/// 3. **Region/window become a crop**, in physical pixels — the grabber returns
///    Retina pixels while CoreGraphics geometry is in logical points.
#[cfg(target_os = "macos")]
fn macos_grabber(cmd: &mut Command, target: &CaptureTarget) -> Result<Option<String>> {
    use crate::screens_impl;

    // Which display does this capture live on, and what do we crop out of it?
    let (screen_ordinal, crop) = match target {
        CaptureTarget::FullScreen => (0usize, None),
        CaptureTarget::Region(r) => {
            let (ordinal, monitor) = monitor_containing(r.x, r.y);
            (ordinal, Some(local_rect(*r, monitor)))
        }
        CaptureTarget::Window(title) => {
            let bounds = screens_impl::window_bounds(title)
                .with_context(|| format!("no on-screen window titled {title:?}"))?;
            let (ordinal, monitor) = monitor_containing(bounds.x, bounds.y);
            (ordinal, Some(local_rect(bounds, monitor)))
        }
    };

    let device = screen_device_index(screen_ordinal)?;
    cmd.args(["-f", "avfoundation"])
        // Without these the recording has no pointer and no click feedback.
        .args(["-capture_cursor", "1"])
        .args(["-capture_mouse_clicks", "1"])
        // Pin the input format so ffmpeg doesn't try to negotiate the *output*
        // pixel format against the device and warn about it.
        .args(["-pixel_format", "bgr0"])
        .args(["-i", &format!("{device}:none")]);

    let filter = crop.map(|r| {
        let scale = screens_impl::display_scale_at(r.origin_x, r.origin_y);
        // crop takes even dimensions for yuv420p; round down to be safe.
        let even = |v: f64| (v.max(2.0) as i64) & !1;
        format!(
            "crop={}:{}:{}:{}",
            even(r.width * scale),
            even(r.height * scale),
            (r.x * scale).max(0.0) as i64,
            (r.y * scale).max(0.0) as i64,
        )
    });
    Ok(filter)
}

/// A capture rect expressed relative to its display, keeping the original
/// global origin around so the caller can look up that display's scale.
#[cfg(target_os = "macos")]
struct LocalRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    origin_x: f64,
    origin_y: f64,
}

/// Re-express a global-desktop rect relative to the display it sits on.
#[cfg(target_os = "macos")]
fn local_rect(r: aperture_core::Rect, monitor: aperture_core::Rect) -> LocalRect {
    LocalRect {
        x: r.x - monitor.x,
        y: r.y - monitor.y,
        width: r.width,
        height: r.height,
        origin_x: r.x,
        origin_y: r.y,
    }
}

/// Find the display containing `(x, y)`, returning its ordinal and bounds.
/// Falls back to the primary display so an off-screen rect still records
/// something rather than failing.
#[cfg(target_os = "macos")]
fn monitor_containing(x: f64, y: f64) -> (usize, aperture_core::Rect) {
    let monitors = crate::screens_impl::list_monitors();
    for m in &monitors {
        if x >= m.bounds.x
            && x < m.bounds.x + m.bounds.width
            && y >= m.bounds.y
            && y < m.bounds.y + m.bounds.height
        {
            return (m.index, m.bounds);
        }
    }
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .map(|m| (m.index, m.bounds))
        .unwrap_or((0, aperture_core::Rect::new(0.0, 0.0, 0.0, 0.0)))
}

/// avfoundation device index for the `n`th "Capture screen" device.
///
/// Cached: the enumeration costs an ffmpeg process launch and the thumbnail
/// grid would otherwise pay it once per tile.
#[cfg(target_os = "macos")]
fn screen_device_index(ordinal: usize) -> Result<u32> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Vec<u32>> = OnceLock::new();

    let screens = CACHE.get_or_init(|| match enumerate_screen_devices() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("could not enumerate avfoundation devices ({e}); assuming index 1");
            Vec::new()
        }
    });

    if screens.is_empty() {
        // Best-effort fallback matching the historical default.
        return Ok(1);
    }
    screens
        .get(ordinal)
        .or_else(|| screens.first())
        .copied()
        .context("no avfoundation screen-capture device found")
}

/// Parse `ffmpeg -f avfoundation -list_devices true` for screen devices.
///
/// The listing goes to stderr and looks like:
/// ```text
/// [AVFoundation indev @ 0x…] [0] FaceTime HD Camera
/// [AVFoundation indev @ 0x…] [2] Capture screen 0
/// ```
/// ffmpeg exits non-zero here (there is no real input), so we parse the output
/// regardless of status.
#[cfg(target_os = "macos")]
fn enumerate_screen_devices() -> Result<Vec<u32>> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
        .output()
        .context("failed to launch ffmpeg to enumerate capture devices")?;
    let text = String::from_utf8_lossy(&out.stderr);
    let screens = parse_screen_devices(&text);
    if screens.is_empty() {
        bail!("ffmpeg reported no 'Capture screen' avfoundation device");
    }
    Ok(screens)
}

/// Extract the device indices of `Capture screen N` entries, in screen order.
#[cfg(target_os = "macos")]
fn parse_screen_devices(listing: &str) -> Vec<u32> {
    let mut found: Vec<(u32, u32)> = Vec::new(); // (screen ordinal, device index)
    for line in listing.lines() {
        let Some(rest) = line.split("] [").nth(1) else { continue };
        let Some((idx, label)) = rest.split_once(']') else { continue };
        let Ok(device) = idx.trim().parse::<u32>() else { continue };
        let label = label.trim();
        let Some(n) = label.strip_prefix("Capture screen ") else { continue };
        let ordinal = n.trim().parse::<u32>().unwrap_or(found.len() as u32);
        found.push((ordinal, device));
    }
    found.sort_by_key(|(ordinal, _)| *ordinal);
    found.into_iter().map(|(_, device)| device).collect()
}

/// Grab a single still frame of `target` to `out` (a `.png`). Used by the UI
/// to preview monitors and windows before recording.
pub fn grab_thumbnail(target: &CaptureTarget, out: impl AsRef<Path>) -> Result<()> {
    let out = out.as_ref();
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y").args(["-loglevel", "error"]).args(["-framerate", "10"]);
    if let Some(filter) = add_grabber(&mut cmd, target)? {
        cmd.args(["-vf", &filter]);
    }
    cmd.args(["-frames:v", "1"])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let status = cmd.status().context("failed to launch ffmpeg for thumbnail")?;
    if !status.success() || !out.exists() {
        bail!("could not grab a thumbnail for the selected source");
    }
    Ok(())
}

/// Probe a media file for its real dimensions, fps, and duration.
pub fn probe_source(path: impl AsRef<Path>, fallback_fps: f64) -> Result<SourceClip> {
    let path = path.as_ref();
    let out = Command::new("ffprobe")
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height,r_frame_rate:format=duration",
            "-of", "json",
        ])
        .arg(path)
        .output()
        .context("failed to launch ffprobe — is it on PATH?")?;

    if !out.status.success() {
        bail!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let stream = json
        .get("streams")
        .and_then(|s| s.get(0))
        .context("ffprobe returned no video stream")?;
    let width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let fps = stream
        .get("r_frame_rate")
        .and_then(|v| v.as_str())
        .and_then(parse_fraction)
        .unwrap_or(fallback_fps);
    let duration = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    if width == 0 || height == 0 {
        bail!("could not determine video dimensions for {}", path.display());
    }

    Ok(SourceClip {
        video_path: path.to_path_buf(),
        events_path: None,
        audio_paths: Vec::new(),
        size: Size::new(width, height),
        fps,
        duration,
    })
}

/// Parse ffprobe's `"num/den"` frame-rate string.
fn parse_fraction(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/')?;
    let n: f64 = n.parse().ok()?;
    let d: f64 = d.parse().ok()?;
    if d == 0.0 {
        None
    } else {
        Some(n / d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frame_rate_fraction() {
        assert_eq!(parse_fraction("60000/1001"), Some(60000.0 / 1001.0));
        assert_eq!(parse_fraction("30/1"), Some(30.0));
        assert_eq!(parse_fraction("30/0"), None);
    }

    /// Verbatim from `ffmpeg -f avfoundation -list_devices true` on a 14"
    /// MacBook Pro. The screen is device **2**, not 1 — the cameras push it
    /// down the list, which is exactly why the index must not be hardcoded.
    #[cfg(target_os = "macos")]
    #[test]
    fn finds_the_screen_device_past_the_cameras() {
        let listing = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:
[AVFoundation indev @ 0x1] [0] MacBook Pro Camera
[AVFoundation indev @ 0x1] [1] MacBook Pro Desk View Camera
[AVFoundation indev @ 0x1] [2] Capture screen 0
[AVFoundation indev @ 0x1] AVFoundation audio devices:
[AVFoundation indev @ 0x1] [0] MacBook Pro Microphone
";
        assert_eq!(parse_screen_devices(listing), vec![2]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn orders_multiple_screens_by_their_ordinal() {
        // Device index order and screen order need not agree; we key on the
        // "Capture screen N" ordinal so monitor 0 maps to screen 0.
        let listing = "\
[AVFoundation indev @ 0x1] [3] Capture screen 1
[AVFoundation indev @ 0x1] [1] Capture screen 0
";
        assert_eq!(parse_screen_devices(listing), vec![1, 3]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ignores_cameras_and_audio_devices() {
        let listing = "\
[AVFoundation indev @ 0x1] [0] Logitech BRIO
[AVFoundation indev @ 0x1] [1] MacBook Pro Microphone
";
        assert!(parse_screen_devices(listing).is_empty());
    }
}
