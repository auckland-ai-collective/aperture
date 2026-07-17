//! Cursor smoothing and resampling.
//!
//! Raw OS cursor samples are noisy and arrive at irregular intervals. To make
//! the cursor glide (spec items 7 & 17) we run each axis through a
//! [1€ filter](https://gery.casiez.net/1euro/) — a low-lag adaptive low-pass
//! filter that is gentle when the cursor is slow and responsive when it darts.
//!
//! The output is a clean, evenly-sampled cursor path that a later stage can
//! composite as a synthetic cursor (allowing post-record size adjustment and
//! motion blur) on top of the recording.

use aperture_core::{EventStream, InputEvent, Point};
use serde::{Deserialize, Serialize};

/// One-dimensional 1€ filter.
#[derive(Debug, Clone)]
struct OneEuro {
    min_cutoff: f64,
    beta: f64,
    d_cutoff: f64,
    x_prev: Option<f64>,
    dx_prev: f64,
    t_prev: f64,
}

impl OneEuro {
    fn new(min_cutoff: f64, beta: f64, d_cutoff: f64) -> Self {
        Self {
            min_cutoff,
            beta,
            d_cutoff,
            x_prev: None,
            dx_prev: 0.0,
            t_prev: 0.0,
        }
    }

    fn alpha(cutoff: f64, dt: f64) -> f64 {
        let tau = 1.0 / (2.0 * std::f64::consts::PI * cutoff);
        1.0 / (1.0 + tau / dt)
    }

    fn filter(&mut self, t: f64, x: f64) -> f64 {
        let Some(x_prev) = self.x_prev else {
            self.x_prev = Some(x);
            self.t_prev = t;
            return x;
        };
        let dt = (t - self.t_prev).max(1e-4);

        // Filtered derivative.
        let dx = (x - x_prev) / dt;
        let a_d = Self::alpha(self.d_cutoff, dt);
        let dx_hat = a_d * dx + (1.0 - a_d) * self.dx_prev;

        // Adaptive cutoff.
        let cutoff = self.min_cutoff + self.beta * dx_hat.abs();
        let a = Self::alpha(cutoff, dt);
        let x_hat = a * x + (1.0 - a) * x_prev;

        self.x_prev = Some(x_hat);
        self.dx_prev = dx_hat;
        self.t_prev = t;
        x_hat
    }
}

/// Smoothing strength / responsiveness.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmoothingConfig {
    /// Lower = smoother but laggier at slow speeds.
    pub min_cutoff: f64,
    /// Higher = snappier response to fast motion.
    pub beta: f64,
    /// Derivative cutoff; rarely needs tuning.
    pub d_cutoff: f64,
    /// Output sample rate in Hz (matches render fps).
    pub sample_hz: f64,
}

impl Default for SmoothingConfig {
    fn default() -> Self {
        Self {
            min_cutoff: 1.2,
            beta: 0.015,
            d_cutoff: 1.0,
            sample_hz: 60.0,
        }
    }
}

/// A cursor position at a point in time (seconds from start).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CursorSample {
    pub t: f64,
    pub pos: Point,
}

/// Extract raw cursor positions (move + click) from a stream, in time order.
fn raw_samples(stream: &EventStream) -> Vec<CursorSample> {
    let mut out: Vec<CursorSample> = stream
        .events
        .iter()
        .filter_map(|e| match e {
            InputEvent::Move { t, pos }
            | InputEvent::MouseDown { t, pos, .. }
            | InputEvent::MouseUp { t, pos, .. } => Some(CursorSample { t: *t, pos: *pos }),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// Produce a smoothed, evenly-sampled cursor path over the recording.
pub fn smooth_path(stream: &EventStream, cfg: &SmoothingConfig) -> Vec<CursorSample> {
    let raw = raw_samples(stream);
    if raw.is_empty() {
        return Vec::new();
    }

    let mut fx = OneEuro::new(cfg.min_cutoff, cfg.beta, cfg.d_cutoff);
    let mut fy = OneEuro::new(cfg.min_cutoff, cfg.beta, cfg.d_cutoff);

    // First pass: filter the raw irregular samples.
    let filtered: Vec<CursorSample> = raw
        .iter()
        .map(|s| CursorSample {
            t: s.t,
            pos: Point::new(fx.filter(s.t, s.pos.x), fy.filter(s.t, s.pos.y)),
        })
        .collect();

    // Second pass: resample onto an even grid via linear interpolation so the
    // render always has a value per output frame.
    resample(&filtered, cfg.sample_hz, stream.duration)
}

fn resample(path: &[CursorSample], hz: f64, duration: f64) -> Vec<CursorSample> {
    if path.is_empty() {
        return Vec::new();
    }
    let dt = 1.0 / hz.max(1.0);
    let end = duration.max(path.last().unwrap().t);
    let n = (end / dt).floor() as usize + 1;

    let mut out = Vec::with_capacity(n);
    let mut j = 0;
    for i in 0..n {
        let t = i as f64 * dt;
        while j + 1 < path.len() && path[j + 1].t < t {
            j += 1;
        }
        let pos = if j + 1 < path.len() {
            let a = &path[j];
            let b = &path[j + 1];
            let span = (b.t - a.t).max(1e-6);
            let f = ((t - a.t) / span).clamp(0.0, 1.0);
            a.pos.lerp(b.pos, f)
        } else {
            path[j].pos
        };
        out.push(CursorSample { t, pos });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moves(pts: &[(f64, f64, f64)]) -> EventStream {
        let mut s = EventStream::new(1920, 1080, pts.last().map(|p| p.0).unwrap_or(0.0));
        s.events = pts
            .iter()
            .map(|(t, x, y)| InputEvent::Move {
                t: *t,
                pos: Point::new(*x, *y),
            })
            .collect();
        s
    }

    #[test]
    fn empty_stream_smooths_to_nothing() {
        let s = EventStream::new(100, 100, 0.0);
        assert!(smooth_path(&s, &SmoothingConfig::default()).is_empty());
    }

    #[test]
    fn resamples_to_even_grid() {
        let s = moves(&[(0.0, 0.0, 0.0), (1.0, 100.0, 0.0)]);
        let cfg = SmoothingConfig {
            sample_hz: 10.0,
            ..Default::default()
        };
        let path = smooth_path(&s, &cfg);
        // ~11 samples across [0,1]s at 10 Hz.
        assert!(path.len() >= 10);
        for w in path.windows(2) {
            let dt = w[1].t - w[0].t;
            assert!((dt - 0.1).abs() < 1e-6);
        }
    }

    #[test]
    fn smoothing_reduces_jitter() {
        // Noisy zig-zag around a straight line.
        let mut pts = Vec::new();
        for i in 0..=20 {
            let t = i as f64 * 0.05;
            let jitter = if i % 2 == 0 { 30.0 } else { -30.0 };
            pts.push((t, i as f64 * 50.0, 500.0 + jitter));
        }
        let s = moves(&pts);
        let path = smooth_path(&s, &SmoothingConfig::default());
        // Mid-path y should be pulled toward 500, not the ±30 extremes.
        let mid = path[path.len() / 2].pos.y;
        assert!((mid - 500.0).abs() < 30.0, "expected smoothing, got {mid}");
    }
}
