//! ffmpeg/ffprobe-backed screen capture and media probing.
//!
//! For P0, screen capture is delegated to ffmpeg's platform grabbers
//! (`gdigrab` on Windows, `avfoundation` on macOS). This gives us a real,
//! hardware-friendly recording today; the native ScreenCaptureKit / WGC
//! backends slot in behind the same [`ScreenCapture`] surface later.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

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
    /// Monotonic start, used to recover the true real-time span on stop.
    started: Instant,
}

impl ScreenCapture {
    /// Begin capturing to `output` (an `.mp4`) at `fps`.
    pub fn start(target: CaptureTarget, output: impl AsRef<Path>, fps: f64) -> Result<Self> {
        let output = output.as_ref().to_path_buf();
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .args(["-loglevel", "error"])
            .args(["-framerate", &fps.to_string()]);

        add_grabber(&mut cmd, &target)?;

        cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .arg(&output)
            // We stop the recording by writing "q" to stdin, so keep it open.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());

        let child = cmd
            .spawn()
            .context("failed to launch ffmpeg — is it on PATH?")?;

        Ok(Self {
            child,
            output,
            fps,
            started: Instant::now(),
        })
    }

    /// Stop the recording gracefully and return the probed source clip.
    pub fn stop(mut self) -> Result<SourceClip> {
        // Real-time span of the capture: measured now, before we send `q`, so it
        // excludes container-finalize time and reflects the last grabbed frame.
        let real_span = self.started.elapsed().as_secs_f64();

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

        let mut clip = probe_source(&self.output, self.fps)?;
        retime_to_wallclock(&self.output, &mut clip, real_span);
        Ok(clip)
    }
}

/// gdigrab requests a constant `-framerate` it often can't sustain on large
/// capture areas: it grabs fewer frames but timestamps them as if the rate were
/// met, so the clip is *shorter than real time* and plays fast-forward (and
/// audio, which is wall-clock, drifts out of sync).
///
/// We measured the true real-time span, so rescale the container timestamps to
/// match it — losslessly (`-itsscale` + stream copy, no re-encode). Only applied
/// when the clip deviates from real time by more than a small threshold.
fn retime_to_wallclock(output: &Path, clip: &mut SourceClip, real_span: f64) {
    if real_span < 0.5 || clip.duration < 0.5 {
        return; // too short to correct meaningfully
    }
    let factor = real_span / clip.duration;
    if (factor - 1.0).abs() <= 0.02 {
        return; // within 2% of real time — leave it alone
    }

    let tmp = output.with_extension("retime.mp4");
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error"])
        .args(["-itsscale", &format!("{factor:.6}")])
        .arg("-i")
        .arg(output)
        .args(["-c", "copy"])
        .arg(&tmp)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok && tmp.exists() && std::fs::rename(&tmp, output).is_ok() {
        // The video now spans real time; its effective fps drops accordingly.
        tracing::info!(
            captured = clip.duration,
            real = real_span,
            factor,
            "retimed capture to wall-clock (gdigrab under-ran the requested fps)"
        );
        clip.duration = real_span;
        clip.fps /= factor;
    } else {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(
            "could not retime capture (factor {factor:.3}); leaving as-is — video may be sped up"
        );
    }
}

fn add_grabber(cmd: &mut Command, target: &CaptureTarget) -> Result<()> {
    if cfg!(windows) {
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
    } else if cfg!(target_os = "macos") {
        // avfoundation: "Capture screen 0" is device index 1 on most Macs.
        cmd.args(["-f", "avfoundation"]);
        match target {
            CaptureTarget::FullScreen => {
                cmd.args(["-i", "1:none"]);
            }
            _ => bail!("region/window capture on macOS is not implemented yet (use FullScreen)"),
        }
    } else {
        bail!("screen capture is not supported on this platform yet");
    }
    Ok(())
}

/// Grab a single still frame of `target` to `out` (a `.png`). Used by the UI
/// to preview monitors and windows before recording.
pub fn grab_thumbnail(target: &CaptureTarget, out: impl AsRef<Path>) -> Result<()> {
    let out = out.as_ref();
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y").args(["-loglevel", "error"]).args(["-framerate", "10"]);
    add_grabber(&mut cmd, target)?;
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
}
