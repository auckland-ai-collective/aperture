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

    for z in zooms {
        let target = fit_to_source_aspect(z.target, source);
        let hold_start = z.range.start + z.transition_in;
        let hold_end = (z.range.end - z.transition_out).max(hold_start);

        keys.push(Key {
            t: z.range.start,
            rect: full,
            smooth_in: false,
        });
        keys.push(Key {
            t: hold_start,
            rect: target,
            smooth_in: true,
        });
        keys.push(Key {
            t: hold_end,
            rect: target,
            smooth_in: false,
        });
        keys.push(Key {
            t: z.range.end,
            rect: full,
            smooth_in: true,
        });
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
pub fn zoom_expressions(project: &Project, fps: f64) -> ZoomExpr {
    let source = project.source.size;
    let sw = source.width as f64;
    let keys = build_keys(project);
    let time = format!("(on/{})", num(fps));

    // z = source_width / viewport_width (1.0 = no zoom).
    let z_body = piecewise(&keys, |r| sw / r.width.max(1.0));
    let x_body = piecewise(&keys, |r| r.x);
    let y_body = piecewise(&keys, |r| r.y);

    // Clamp the window origin so it never leaves the frame (zoompan does not).
    let z = bind(&z_body, &time);
    let x = format!("min(max({}\\,0)\\,iw-iw/zoom)", bind(&x_body, &time));
    let y = format!("min(max({}\\,0)\\,ih-ih/zoom)", bind(&y_body, &time));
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
