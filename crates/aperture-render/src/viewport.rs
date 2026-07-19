//! Turns the project's zoom segments into a continuous virtual-camera path and
//! then into ffmpeg `zoompan` expressions.
//!
//! The camera is a viewport rectangle over the source. At rest it is the whole
//! frame; each zoom segment eases the viewport in to its target, holds, and
//! eases back out. We emit three expressions — `z`, `x`, `y` — for the
//! `zoompan` filter, which (unlike `crop`, whose `w`/`h` are evaluated only
//! once) re-evaluates all three **every output frame**, so the zoom actually
//! animates. `zoompan` exposes `on` (output frame index); time is `on/fps`.

use aperture_core::{Project, Rect, Size, ZoomSegment};
use serde::Serialize;

/// A keyframe of the virtual camera: at `t` seconds the viewport is `rect`.
#[derive(Debug, Clone, Copy)]
struct Key {
    t: f64,
    rect: Rect,
    /// When true, the interval *ending* at this key eases (smoothstep);
    /// otherwise it holds constant.
    smooth_in: bool,
}

/// Normalize a zoom target to the source aspect ratio, guaranteeing the whole
/// target stays visible and the zoom window never distorts.
pub fn fit_to_source_aspect(target: Rect, source: Size) -> Rect {
    let sw = source.width as f64;
    let sh = source.height as f64;
    let z = (sw / target.width.max(1.0))
        .min(sh / target.height.max(1.0))
        .max(1.0);
    let vw = sw / z;
    let vh = sh / z;
    let c = target.center();
    Rect::new(c.x - vw / 2.0, c.y - vh / 2.0, vw, vh).clamp_inside(source.as_rect())
}

/// Gaps between holds shorter than this (seconds) are traversed by *panning*
/// directly from one target to the next at zoom; longer gaps return to the full
/// frame. This is what makes the motion feel organic instead of pumping the
/// zoom in and out on every click.
const PAN_GAP: f64 = 1.3;

fn build_keys(project: &Project) -> Vec<Key> {
    let source = project.source.size;
    let full = source.as_rect();
    let mut zooms: Vec<&ZoomSegment> = project.zooms.iter().collect();
    zooms.sort_by(|a, b| {
        a.range
            .start
            .partial_cmp(&b.range.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut keys = vec![Key {
        t: 0.0,
        rect: full,
        smooth_in: false,
    }];
    if zooms.is_empty() {
        return keys;
    }

    let hold_start = |z: &ZoomSegment| z.range.start + z.transition_in;
    let hold_end =
        |z: &ZoomSegment| (z.range.end - z.transition_out).max(z.range.start + z.transition_in);

    // Approach the first target from the resting full frame.
    let first = zooms[0];
    let t0 = fit_to_source_aspect(first.target, source);
    keys.push(Key { t: first.range.start, rect: full, smooth_in: false });
    keys.push(Key { t: hold_start(first), rect: t0, smooth_in: true });
    keys.push(Key { t: hold_end(first), rect: t0, smooth_in: false });

    for i in 1..zooms.len() {
        let prev = zooms[i - 1];
        let cur = zooms[i];
        let target = fit_to_source_aspect(cur.target, source);
        let gap = cur.range.start - prev.range.end;

        if gap <= PAN_GAP {
            // Glide straight from the previous hold to this one, staying zoomed.
            keys.push(Key { t: hold_start(cur), rect: target, smooth_in: true });
        } else {
            // A real pause: ease back out to full, wait, then zoom in again.
            keys.push(Key { t: prev.range.end, rect: full, smooth_in: true });
            keys.push(Key { t: cur.range.start, rect: full, smooth_in: false });
            keys.push(Key { t: hold_start(cur), rect: target, smooth_in: true });
        }
        keys.push(Key { t: hold_end(cur), rect: target, smooth_in: false });
    }

    // Always finish on the full frame so the viewer ends seeing the whole
    // picture. If the last zoom ended before the recording did, ease out
    // normally and stay full. If the last hold runs to (or past) the end of the
    // capture, pull it in and ease out over the final stretch so the zoom-out
    // completes on the last frame instead of being cut off mid-zoom.
    let last = zooms[zooms.len() - 1];
    let dur = project.source.duration;
    if last.range.end + 1e-3 < dur {
        keys.push(Key { t: last.range.end, rect: full, smooth_in: true });
    } else {
        let outro = 0.5_f64.min(dur * 0.2).max(1e-3);
        let out_start = (dur - outro).max(0.0);
        if let Some(k) = keys.last_mut() {
            if k.t > out_start {
                k.t = out_start;
            }
        }
        keys.push(Key { t: dur, rect: full, smooth_in: true });
    }
    keys
}

fn num(v: f64) -> String {
    format!("{v:.3}")
}

/// Build a piecewise expression for one scalar component over time. The time
/// symbol is the placeholder `T`, bound later to the concrete `on/fps`.
fn piecewise(keys: &[Key], pick: impl Fn(Rect) -> f64) -> String {
    if keys.len() < 2 {
        return num(keys.first().map(|k| pick(k.rect)).unwrap_or(0.0));
    }
    let mut expr = num(pick(keys[keys.len() - 1].rect));
    for w in keys.windows(2).rev() {
        let (a, b) = (w[0], w[1]);
        let va = pick(a.rect);
        let vb = pick(b.rect);
        let dt = (b.t - a.t).max(1e-6);
        let u = format!("((T-{})/{})", num(a.t), num(dt));
        let frac = if b.smooth_in {
            format!("({u}*{u}*(3-2*{u}))")
        } else {
            u
        };
        let seg = if (vb - va).abs() < 1e-6 {
            num(va)
        } else {
            format!("({}+({})*{})", num(va), num(vb - va), frac)
        };
        expr = format!("if(lt(T\\,{})\\,{seg}\\,{expr})", num(b.t));
    }
    expr
}

/// One keyframe of the resolved virtual-camera path, for inspection/telemetry.
/// `kind` labels how the camera arrives at this key relative to the previous
/// one: `intro`/`zoom-in`, `hold`, `pan`, `zoom-out`, or `start`.
#[derive(Debug, Clone, Serialize)]
pub struct CameraKey {
    pub t: f64,
    pub zoom: f64,
    pub center_x: f64,
    pub center_y: f64,
    pub kind: &'static str,
}

/// Resolve the project's zoom timeline into the actual camera keyframes the
/// renderer animates through (center + zoom over time). This is exactly what
/// drives the zoompan expressions, exposed for the `analyze` tooling so input
/// can be examined against the camera's decisions.
pub fn camera_keys(project: &Project) -> Vec<CameraKey> {
    let sw = project.source.size.width as f64;
    let keys = build_keys(project);
    let mut out = Vec::with_capacity(keys.len());
    for (i, k) in keys.iter().enumerate() {
        let zoom = sw / k.rect.width.max(1.0);
        let prev = if i == 0 { None } else { Some(&keys[i - 1]) };
        let kind = match prev {
            None => "start",
            Some(p) => {
                let pz = sw / p.rect.width.max(1.0);
                let dz = zoom - pz;
                let moved = (p.rect.center().x - k.rect.center().x).abs()
                    + (p.rect.center().y - k.rect.center().y).abs();
                if dz.abs() < 1e-3 && moved < 1.0 {
                    "hold"
                } else if dz > 1e-3 {
                    "zoom-in"
                } else if dz < -1e-3 {
                    "zoom-out"
                } else {
                    "pan"
                }
            }
        };
        out.push(CameraKey {
            t: k.t,
            zoom,
            center_x: k.rect.center().x,
            center_y: k.rect.center().y,
            kind,
        });
    }
    out
}

/// The three `zoompan` expressions (zoom factor + window top-left over time).
pub struct ZoomExpr {
    pub z: String,
    pub x: String,
    pub y: String,
}

impl ZoomExpr {
    /// True when the project has no camera moves (constant z = 1).
    pub fn is_identity(&self) -> bool {
        self.z == "1.000"
    }
}

/// Bind the time placeholder `T` to `on/fps`.
fn bind(expr: &str, time: &str) -> String {
    expr.replace('T', time)
}

/// Generate `zoompan` z/x/y expressions for a project at the given output fps.
///
/// The window is derived from the interpolated **center** and zoom rather than
/// the top-left corner: `x = center_x - iw/(2·zoom)`. This keeps the frame
/// centered on the focus point throughout a zoom-in (so corner zooms actually
/// reach the corner, instead of being pulled toward x=0 as the clamp tightens
/// with zoom), then clamps so the window never leaves the frame.
pub fn zoom_expressions(project: &Project, fps: f64) -> ZoomExpr {
    let source = project.source.size;
    let sw = source.width as f64;
    let keys = build_keys(project);
    let time = format!("(on/{})", num(fps));

    // z = source_width / viewport_width (1.0 = no zoom).
    let z = bind(&piecewise(&keys, |r| sw / r.width.max(1.0)), &time);
    let cx = bind(&piecewise(&keys, |r| r.center().x), &time);
    let cy = bind(&piecewise(&keys, |r| r.center().y), &time);

    let x = format!("min(max(({cx})-iw/(2*zoom)\\,0)\\,iw-iw/zoom)");
    let y = format!("min(max(({cy})-ih/(2*zoom)\\,0)\\,ih-ih/zoom)");
    ZoomExpr { z, x, y }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aperture_core::{Easing, SourceClip, TimeRange};

    fn source() -> SourceClip {
        SourceClip {
            video_path: "raw.mp4".into(),
            events_path: None,
            audio_paths: Vec::new(),
            size: Size::new(1920, 1080),
            fps: 60.0,
            duration: 10.0,
        }
    }

    #[test]
    fn no_zoom_is_identity() {
        let p = Project::new("t", source());
        let e = zoom_expressions(&p, 30.0);
        assert!(e.is_identity(), "z should be constant 1, got {}", e.z);
    }

    #[test]
    fn ends_on_full_frame_when_zoom_runs_to_the_end() {
        let mut p = Project::new("t", source()); // duration 10s
        p.zooms.push(ZoomSegment {
            id: "z1".into(),
            range: TimeRange::new(8.0, 10.0),
            transition_in: 0.4,
            transition_out: 0.4,
            target: Rect::new(0.0, 0.0, 640.0, 360.0),
            easing: Easing::EaseInOut,
            auto: true,
        });
        let keys = camera_keys(&p);
        let last = keys.last().unwrap();
        assert!((last.zoom - 1.0).abs() < 1e-3, "must end zoomed out, got {}", last.zoom);
        assert!((last.t - 10.0).abs() < 0.6, "must end near duration, got {}", last.t);
    }

    #[test]
    fn zoom_expr_animates_over_time() {
        let mut p = Project::new("t", source());
        p.zooms.push(ZoomSegment {
            id: "z1".into(),
            range: TimeRange::new(2.0, 5.0),
            transition_in: 0.5,
            transition_out: 0.5,
            target: Rect::new(600.0, 300.0, 640.0, 360.0),
            easing: Easing::EaseInOut,
            auto: true,
        });
        let e = zoom_expressions(&p, 60.0);
        assert!(e.z.contains("on/60"), "z must reference time: {}", e.z);
        assert!(e.z.contains("if(lt("), "z must be piecewise");
        assert!(e.z.contains("(3-2*"), "z must ease with smoothstep");
        assert!(!e.is_identity());
        // Window origin clamped.
        assert!(e.x.contains("iw-iw/zoom"));
        assert!(e.y.contains("ih-ih/zoom"));
    }
}
