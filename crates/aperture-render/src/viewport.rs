//! Turns the project's zoom segments into a continuous virtual-camera path and
//! then into ffmpeg `crop` expressions.
//!
//! The camera is a viewport rectangle over the source. At rest it is the whole
//! frame; each zoom segment eases the viewport in to its target, holds, and
//! eases back out. We emit four expressions — `w`, `h`, `x`, `y` — that the
//! `crop` filter evaluates per output frame using its `t` (seconds) variable.
//! Cropping to the viewport and then scaling back up produces the zoom.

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
/// target stays visible and the crop never distorts.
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

/// Build a piecewise expression for one scalar component of the viewport.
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
        let u = format!("((t-{})/{})", num(a.t), num(dt));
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
        expr = format!("if(lt(t\\,{})\\,{seg}\\,{expr})", num(b.t));
    }
    expr
}

/// The four `crop` expressions (viewport w/h/x/y over time).
pub struct CropExpr {
    pub w: String,
    pub h: String,
    pub x: String,
    pub y: String,
}

impl CropExpr {
    /// True when the project has no camera moves (identity crop).
    pub fn is_identity(&self, source: Size) -> bool {
        self.w == num(source.width as f64) && self.h == num(source.height as f64)
    }
}

/// Generate `crop` w/h/x/y expressions for a project's zoom timeline.
pub fn crop_expressions(project: &Project) -> CropExpr {
    let keys = build_keys(project);
    CropExpr {
        w: piecewise(&keys, |r| r.width),
        h: piecewise(&keys, |r| r.height),
        x: piecewise(&keys, |r| r.x),
        y: piecewise(&keys, |r| r.y),
    }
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
        let e = crop_expressions(&p);
        assert!(e.is_identity(Size::new(1920, 1080)));
        assert_eq!(e.w, "1920.000");
    }

    #[test]
    fn zoom_expr_is_piecewise_over_time() {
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
        let e = crop_expressions(&p);
        assert!(e.w.contains("if(lt(t"), "w must be piecewise over t: {}", e.w);
        assert!(!e.is_identity(Size::new(1920, 1080)));
        // Smoothstep marker present on the eased interval.
        assert!(e.w.contains("(3-2*"));
    }
}
