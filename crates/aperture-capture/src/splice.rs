//! Excise paused spans from a finished recording ("cut in post" pause).
//!
//! The recorder never actually stops while paused — screen, audio, and event
//! capture all keep running on one continuous timeline. Instead the UI records
//! the `(pause, resume)` spans (seconds from the start of the recording) and, at
//! Stop, we cut those spans out of every stream so the final has no gap:
//!
//! * the video (`raw.mp4`) is rebuilt from its kept ranges,
//! * each captured audio WAV is rebuilt the same way, and
//! * the event stream drops paused-span events and shifts later timestamps back.
//!
//! Keeping this here (rather than in the GUI) makes the timeline maths a pure,
//! unit-testable function and lets the CLI reuse it later.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use aperture_core::{EventStream, InputEvent};

use crate::ffmpeg::probe_source;

/// Cut every paused span out of a recording in place.
///
/// `spans` are `(pause, resume)` pairs in seconds from the start of the
/// recording. `video` is rewritten; each existing `audio` WAV is rewritten;
/// `events_path` (if present) is re-timed. Returns the new video duration.
///
/// A no-op (returns the probed duration unchanged) when `spans` is empty.
pub fn splice_out_pauses(
    video: &Path,
    audio: &[PathBuf],
    events_path: Option<&Path>,
    spans: &[(f64, f64)],
    fps: f64,
) -> Result<f64> {
    let orig = probe_source(video, fps)?;
    let spans = normalize_spans(spans, orig.duration);
    if spans.is_empty() {
        return Ok(orig.duration);
    }
    let ranges = keep_ranges(&spans, orig.duration);
    if ranges.is_empty() {
        bail!("pause spans cover the entire recording — nothing left to keep");
    }

    // Video: trim each kept range to origin, then concat.
    splice_media(video, &ranges, MediaKind::Video)
        .with_context(|| format!("splicing video {}", video.display()))?;
    // Audio: same, per track.
    for track in audio {
        if track.exists() {
            splice_media(track, &ranges, MediaKind::Audio)
                .with_context(|| format!("splicing audio {}", track.display()))?;
        }
    }
    // Events: drop + shift on the same timeline.
    if let Some(path) = events_path {
        if path.exists() {
            retime_events_file(path, &spans)
                .with_context(|| format!("retiming events {}", path.display()))?;
        }
    }

    Ok(probe_source(video, fps).map(|s| s.duration).unwrap_or(orig.duration - paused_total(&spans)))
}

#[derive(Clone, Copy)]
enum MediaKind {
    Video,
    Audio,
}

/// Rebuild `media` from `ranges` via an ffmpeg trim+concat filter, replacing the
/// file in place through a temp sibling.
fn splice_media(media: &Path, ranges: &[(f64, f64)], kind: MediaKind) -> Result<()> {
    let ext = media.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let tmp = media.with_extension(format!("splice.{ext}"));

    let filter = build_filter(ranges, kind);
    let map = match kind {
        MediaKind::Video => "[outv]",
        MediaKind::Audio => "[outa]",
    };

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .args(["-loglevel", "error"])
        .arg("-i")
        .arg(media)
        .args(["-filter_complex", &filter])
        .args(["-map", map]);
    match kind {
        MediaKind::Video => {
            cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]);
        }
        MediaKind::Audio => {
            cmd.args(["-c:a", "pcm_s16le"]);
        }
    }
    cmd.arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

    let status = cmd.status().context("failed to launch ffmpeg for splice")?;
    if !status.success() || !tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
        bail!("ffmpeg failed to splice {}", media.display());
    }
    // Swap the spliced file into place.
    std::fs::rename(&tmp, media)
        .with_context(|| format!("replacing {} with spliced output", media.display()))?;
    Ok(())
}

/// Build a `trim`/`concat` filtergraph that keeps only `ranges`.
fn build_filter(ranges: &[(f64, f64)], kind: MediaKind) -> String {
    let (trim, setpts, label, out, concat_tail) = match kind {
        MediaKind::Video => ("trim", "setpts=PTS-STARTPTS", "v", "outv", "v=1:a=0"),
        MediaKind::Audio => ("atrim", "asetpts=PTS-STARTPTS", "a", "outa", "v=0:a=1"),
    };
    let mut fc = String::new();
    for (i, (start, end)) in ranges.iter().enumerate() {
        fc += &format!("[0:{label}]{trim}=start={start}:end={end},{setpts}[{label}{i}];");
    }
    for i in 0..ranges.len() {
        fc += &format!("[{label}{i}]");
    }
    fc += &format!("concat=n={}:{concat_tail}[{out}]", ranges.len());
    fc
}

/// Load, retime, and rewrite an `events.json`.
fn retime_events_file(path: &Path, spans: &[(f64, f64)]) -> Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut stream: EventStream = serde_json::from_str(&text)?;
    remap_events(spans, &mut stream);
    std::fs::write(path, serde_json::to_string_pretty(&stream)?)?;
    Ok(())
}

/// Drop events inside paused spans and shift later events back so the timeline
/// is continuous. Also shrinks `duration` by the total paused time.
///
/// `spans` need not be sorted or clamped; this normalizes a copy.
pub fn remap_events(spans: &[(f64, f64)], stream: &mut EventStream) {
    let spans = normalize_spans(spans, stream.duration);
    if spans.is_empty() {
        return;
    }
    stream.events.retain_mut(|e| match shifted_time(e.time(), &spans) {
        Some(nt) => {
            set_time(e, nt);
            true
        }
        None => false,
    });
    stream.duration = (stream.duration - paused_total(&spans)).max(0.0);
}

/// Where `t` lands on the spliced timeline, or `None` if it falls inside a
/// paused span (and should be dropped). `spans` must be sorted and disjoint.
fn shifted_time(t: f64, spans: &[(f64, f64)]) -> Option<f64> {
    let mut shift = 0.0;
    for (s, e) in spans {
        if t >= *e {
            shift += e - s;
        } else if t >= *s {
            return None; // inside the pause
        } else {
            break; // span is entirely after t
        }
    }
    Some(t - shift)
}

/// Set an event's timestamp (fields are public but there is no setter in core).
fn set_time(e: &mut InputEvent, nt: f64) {
    match e {
        InputEvent::Move { t, .. }
        | InputEvent::MouseDown { t, .. }
        | InputEvent::MouseUp { t, .. }
        | InputEvent::Scroll { t, .. }
        | InputEvent::KeyDown { t, .. } => *t = nt,
    }
}

/// Sort, clamp to `[0, duration]`, drop empties, and merge overlaps so the rest
/// of the module can assume clean, disjoint, ascending spans.
fn normalize_spans(spans: &[(f64, f64)], duration: f64) -> Vec<(f64, f64)> {
    let mut v: Vec<(f64, f64)> = spans
        .iter()
        .map(|(s, e)| (s.clamp(0.0, duration), e.clamp(0.0, duration)))
        .filter(|(s, e)| e - s > 1e-6)
        .collect();
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (s, e) in v {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// The kept ranges = complement of `spans` within `[0, duration]`.
fn keep_ranges(spans: &[(f64, f64)], duration: f64) -> Vec<(f64, f64)> {
    let mut ranges = Vec::new();
    let mut cursor = 0.0_f64;
    for (s, e) in spans {
        if *s > cursor {
            ranges.push((cursor, *s));
        }
        cursor = cursor.max(*e);
    }
    if cursor < duration {
        ranges.push((cursor, duration));
    }
    ranges
}

fn paused_total(spans: &[(f64, f64)]) -> f64 {
    spans.iter().map(|(s, e)| e - s).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aperture_core::{MouseButton, Point};

    fn stream_with(times: &[f64], duration: f64) -> EventStream {
        let mut s = EventStream::new(1920, 1080, duration);
        s.events = times
            .iter()
            .map(|&t| InputEvent::MouseDown {
                t,
                pos: Point::new(0.0, 0.0),
                button: MouseButton::Left,
            })
            .collect();
        s
    }

    #[test]
    fn keeps_complement_of_spans() {
        assert_eq!(keep_ranges(&[(2.0, 4.0)], 10.0), vec![(0.0, 2.0), (4.0, 10.0)]);
        // A pause at the very start yields a single trailing range.
        assert_eq!(keep_ranges(&[(0.0, 3.0)], 10.0), vec![(3.0, 10.0)]);
    }

    #[test]
    fn normalizes_and_merges_overlaps() {
        // Unsorted, overlapping, and out-of-bounds spans collapse cleanly.
        let n = normalize_spans(&[(5.0, 7.0), (2.0, 6.0), (-1.0, 1.0)], 10.0);
        assert_eq!(n, vec![(0.0, 1.0), (2.0, 7.0)]);
    }

    #[test]
    fn drops_paused_events_and_shifts_the_rest() {
        // Pause 2..4 (2s) and 6..7 (1s). Events at 3 and 6.5 are inside pauses.
        let mut s = stream_with(&[1.0, 3.0, 5.0, 6.5, 8.0], 10.0);
        remap_events(&[(2.0, 4.0), (6.0, 7.0)], &mut s);
        let times: Vec<f64> = s.events.iter().map(|e| e.time()).collect();
        // 1 -> 1, 3 dropped, 5 -> 3 (−2), 6.5 dropped, 8 -> 5 (−3).
        assert_eq!(times, vec![1.0, 3.0, 5.0]);
        assert_eq!(s.duration, 7.0); // 10 − 3s paused
    }

    #[test]
    fn no_spans_is_a_no_op() {
        let mut s = stream_with(&[1.0, 2.0], 5.0);
        let before = s.events.clone();
        remap_events(&[], &mut s);
        assert_eq!(s.events, before);
        assert_eq!(s.duration, 5.0);
    }
}
