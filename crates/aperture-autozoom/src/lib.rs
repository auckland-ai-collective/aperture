//! The auto-zoom engine.
//!
//! Given the recorded input-event stream, produce a set of [`ZoomSegment`]s that
//! make the output *look edited* with no manual keyframing — the core of
//! Aperture's automation-first promise.
//!
//! ## Algorithm
//!
//! 1. **Attention points.** Clicks are strong attention signals; **typing** is
//!    just as important — while the user edits, the zoom must stay on that spot
//!    so the text is readable — and it is anchored to the caret (the most recent
//!    click). Sustained cursor dwell is a weaker signal used when nothing else is
//!    happening, so attention follows the mouse once typing stops.
//! 2. **Clustering.** Consecutive attention points close in *time* and *space*
//!    are merged into one activity cluster, so a burst of clicks in a dialog — or
//!    a run of keystrokes in a field — becomes a single hold rather than a jitter
//!    of zooms.
//! 3. **Framing.** Each cluster becomes a viewport rect: a sub-rectangle of the
//!    source with the source's aspect ratio, scaled by the configured zoom,
//!    grown if needed to enclose all of the cluster's points, centered on the
//!    cluster centroid, and clamped inside the frame.
//! 4. **Timing.** The hold spans from just before the first point to a beat
//!    after the last, with eased transitions in/out. Nearby segments are merged.
//!
//! The result is deterministic and pure — no I/O, fully unit-tested — and is
//! identical to a manually authored segment at render time (spec item 5 vs. 6).

use aperture_core::{EventStream, InputEvent, Point, Rect, Size, TimeRange, ZoomSegment};
use serde::{Deserialize, Serialize};

/// Tunable parameters for the auto-zoom engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoZoomConfig {
    /// Target zoom factor at the hold (2.0 = source shown at half size).
    pub zoom: f64,
    /// Max seconds between two attention points for them to share a cluster.
    pub merge_gap: f64,
    /// Attention points within this fraction of the source diagonal are merged.
    pub merge_radius_frac: f64,
    /// Seconds of lead-in before the first point of a cluster.
    pub lead_in: f64,
    /// Seconds to keep holding after the last point of a cluster.
    pub hold_after: f64,
    /// Ease-in / ease-out transition duration, seconds.
    pub transition: f64,
    /// Segments whose gap is smaller than this are merged into one hold.
    pub min_gap_between: f64,
    /// Padding around a cluster's bounding box, as a fraction of source width.
    pub cluster_margin_frac: f64,
    /// If true, cursor dwell (staying still) also generates zooms when there
    /// are no clicks nearby.
    pub use_dwell: bool,
    /// Dwell detection: cursor must stay within this fraction of the diagonal…
    pub dwell_radius_frac: f64,
    /// …for at least this many seconds to count as an attention point.
    pub dwell_time: f64,
}

impl Default for AutoZoomConfig {
    fn default() -> Self {
        Self {
            zoom: 2.0,
            // Tolerate typing/thinking pauses within one hold: a run of keystrokes
            // (or clicks) up to this far apart stays one cluster, so the zoom does
            // not pump out between words.
            merge_gap: 2.0,
            merge_radius_frac: 0.16,
            lead_in: 0.35,
            // Keep holding after the last click/keystroke, so the zoom lingers on
            // the work instead of snapping out the instant activity pauses.
            hold_after: 1.5,
            transition: 0.45,
            min_gap_between: 0.8,
            cluster_margin_frac: 0.06,
            use_dwell: true,
            dwell_radius_frac: 0.03,
            dwell_time: 1.4,
        }
    }
}

/// An attention point: a moment and place the viewer should be looking.
#[derive(Debug, Clone, Copy)]
struct Attention {
    t: f64,
    pos: Point,
}

/// A temporal+spatial cluster of attention points.
#[derive(Debug, Clone)]
struct Cluster {
    first_t: f64,
    last_t: f64,
    points: Vec<Point>,
}

impl Cluster {
    fn centroid(&self) -> Point {
        let n = self.points.len().max(1) as f64;
        let (sx, sy) = self
            .points
            .iter()
            .fold((0.0, 0.0), |(ax, ay), p| (ax + p.x, ay + p.y));
        Point::new(sx / n, sy / n)
    }

    /// Bounding box enclosing all points.
    fn bbox(&self) -> Rect {
        let mut min = self.points[0];
        let mut max = self.points[0];
        for p in &self.points[1..] {
            min.x = min.x.min(p.x);
            min.y = min.y.min(p.y);
            max.x = max.x.max(p.x);
            max.y = max.y.max(p.y);
        }
        Rect::new(min.x, min.y, max.x - min.x, max.y - min.y)
    }
}

/// Generate auto-zoom segments for a recorded stream.
pub fn generate(stream: &EventStream, cfg: &AutoZoomConfig) -> Vec<ZoomSegment> {
    let source = Size::new(stream.source_width, stream.source_height);
    let attention = collect_attention(stream, cfg);
    if attention.is_empty() {
        return Vec::new();
    }

    let diag = ((source.width as f64).powi(2) + (source.height as f64).powi(2)).sqrt();
    let merge_radius = diag * cfg.merge_radius_frac;

    let clusters = cluster(&attention, cfg.merge_gap, merge_radius);

    let mut segments: Vec<ZoomSegment> = clusters
        .iter()
        .enumerate()
        .map(|(i, c)| frame_cluster(i, c, source, cfg, stream.duration))
        .collect();

    merge_adjacent(&mut segments, cfg, source);

    // Assign stable ids after merging.
    for (i, s) in segments.iter_mut().enumerate() {
        s.id = format!("auto-{}", i + 1);
    }
    segments
}

/// A recorded attention point, for telemetry/analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttentionInfo {
    pub t: f64,
    pub x: f64,
    pub y: f64,
}

/// A cluster of attention points as the engine grouped them, for analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterInfo {
    pub first_t: f64,
    pub last_t: f64,
    pub center_x: f64,
    pub center_y: f64,
    pub points: usize,
    pub bbox_w: f64,
    pub bbox_h: f64,
}

/// Re-derive the attention points and clusters the engine would use, so a
/// recording's input can be examined against the zooms it produced.
pub fn analyze_input(
    stream: &EventStream,
    cfg: &AutoZoomConfig,
) -> (Vec<AttentionInfo>, Vec<ClusterInfo>) {
    let attention = collect_attention(stream, cfg);
    let diag = ((stream.source_width as f64).powi(2) + (stream.source_height as f64).powi(2)).sqrt();
    let merge_radius = diag * cfg.merge_radius_frac;
    let clusters = cluster(&attention, cfg.merge_gap, merge_radius);

    let att = attention
        .iter()
        .map(|a| AttentionInfo {
            t: a.t,
            x: a.pos.x,
            y: a.pos.y,
        })
        .collect();
    let ci = clusters
        .iter()
        .map(|c| {
            let center = c.centroid();
            let bbox = c.bbox();
            ClusterInfo {
                first_t: c.first_t,
                last_t: c.last_t,
                center_x: center.x,
                center_y: center.y,
                points: c.points.len(),
                bbox_w: bbox.width,
                bbox_h: bbox.height,
            }
        })
        .collect();
    (att, ci)
}

/// Build the list of attention points from clicks, typing, and idle dwell.
///
/// * **Clicks** are the primary anchors — where the user placed the caret/focus.
/// * **Typing** must keep the zoom on the place being edited. A `KeyDown` carries
///   no position, so each keystroke is anchored to the most recent click (the
///   caret), falling back to the cursor position. Because those points land at
///   the click's location and stream in <`merge_gap` apart, a typing burst stays
///   inside one cluster and the zoom holds there while the user works — the whole
///   point of this pass.
/// * **Dwell** (the cursor coming to rest) is a weaker signal used only in quiet
///   stretches — no click or keystroke nearby — so once typing stops and the
///   mouse settles somewhere new, attention follows the mouse.
///
/// Points outside the captured frame are dropped: on a multi-monitor setup the
/// cursor can click on another display, and those coordinates fall outside the
/// recording — they must not create phantom zooms at the frame edge.
fn collect_attention(stream: &EventStream, cfg: &AutoZoomConfig) -> Vec<Attention> {
    let w = stream.source_width as f64;
    let h = stream.source_height as f64;
    let on_screen = |a: &Attention| a.pos.x >= 0.0 && a.pos.x <= w && a.pos.y >= 0.0 && a.pos.y <= h;

    // Clicks — strong anchors, kept sorted for the keystroke lookup below.
    let clicks: Vec<Attention> = stream
        .clicks()
        .filter_map(|e| e.position().map(|pos| Attention { t: e.time(), pos }))
        .filter(on_screen)
        .collect();

    let mut pts = clicks.clone();

    // Typing — anchor each keystroke to the current focus so the zoom stays put.
    for t in stream.events.iter().filter_map(|e| match e {
        InputEvent::KeyDown { t, .. } => Some(*t),
        _ => None,
    }) {
        if let Some(pos) = last_click_pos(t, &clicks).or_else(|| cursor_at(stream, t)) {
            let a = Attention { t, pos };
            if on_screen(&a) {
                pts.push(a);
            }
        }
    }
    pts.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));

    // Dwell — mouse-follow when idle. Kept only where no click/keystroke is
    // within `merge_gap`, so it never fights an active click/type hold.
    if cfg.use_dwell {
        let active: Vec<f64> = pts.iter().map(|a| a.t).collect();
        let mut extra: Vec<Attention> = detect_dwell(stream, cfg)
            .into_iter()
            .filter(on_screen)
            .filter(|d| active.iter().all(|&t| (t - d.t).abs() > cfg.merge_gap))
            .collect();
        if !extra.is_empty() {
            pts.append(&mut extra);
            pts.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    pts
}

/// Position of the most recent click at or before `t` (clicks are sorted).
fn last_click_pos(t: f64, clicks: &[Attention]) -> Option<Point> {
    clicks.iter().rev().find(|c| c.t <= t).map(|c| c.pos)
}

/// Interpolate the cursor position at `t` from the nearest earlier `Move`.
fn cursor_at(stream: &EventStream, t: f64) -> Option<Point> {
    stream
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            InputEvent::Move { t: mt, pos } if *mt <= t => Some(*pos),
            _ => None,
        })
        .or_else(|| {
            // Before the first move: fall back to the earliest known cursor pos.
            stream.events.iter().find_map(|e| match e {
                InputEvent::Move { pos, .. } => Some(*pos),
                _ => None,
            })
        })
}

/// Detect stretches where the cursor stayed put — a weaker attention signal.
fn detect_dwell(stream: &EventStream, cfg: &AutoZoomConfig) -> Vec<Attention> {
    let diag = ((stream.source_width as f64).powi(2) + (stream.source_height as f64).powi(2)).sqrt();
    let radius = diag * cfg.dwell_radius_frac;

    let moves: Vec<(f64, Point)> = stream
        .events
        .iter()
        .filter_map(|e| match e {
            InputEvent::Move { t, pos } => Some((*t, *pos)),
            _ => None,
        })
        .collect();

    let mut out = Vec::new();
    let mut i = 0;
    while i < moves.len() {
        let (start_t, anchor) = moves[i];
        let mut j = i + 1;
        while j < moves.len() && moves[j].1.distance(anchor) <= radius {
            j += 1;
        }
        let end_t = moves[j.saturating_sub(1).max(i)].0;
        if end_t - start_t >= cfg.dwell_time {
            out.push(Attention {
                t: start_t,
                pos: anchor,
            });
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// Greedy temporal+spatial clustering of attention points.
fn cluster(points: &[Attention], merge_gap: f64, merge_radius: f64) -> Vec<Cluster> {
    let mut clusters: Vec<Cluster> = Vec::new();
    for a in points {
        match clusters.last_mut() {
            Some(c)
                if a.t - c.last_t <= merge_gap && a.pos.distance(c.centroid()) <= merge_radius =>
            {
                c.last_t = a.t;
                c.points.push(a.pos);
            }
            _ => clusters.push(Cluster {
                first_t: a.t,
                last_t: a.t,
                points: vec![a.pos],
            }),
        }
    }
    clusters
}

/// Turn one cluster into a framed, timed zoom segment.
fn frame_cluster(
    idx: usize,
    c: &Cluster,
    source: Size,
    cfg: &AutoZoomConfig,
    duration: f64,
) -> ZoomSegment {
    let bounds = source.as_rect();

    // Base viewport: source shrunk by the zoom factor, keeping source aspect.
    let mut vw = source.width as f64 / cfg.zoom;
    let mut vh = source.height as f64 / cfg.zoom;

    // Grow to enclose the cluster's spread plus margin, preserving aspect.
    let margin = source.width as f64 * cfg.cluster_margin_frac;
    let bbox = c.bbox();
    let need_w = bbox.width + margin * 2.0;
    let need_h = bbox.height + margin * 2.0;
    if need_w > vw || need_h > vh {
        let scale = (need_w / vw).max(need_h / vh);
        vw *= scale;
        vh *= scale;
    }
    // Never exceed the source.
    vw = vw.min(source.width as f64);
    vh = vh.min(source.height as f64);

    let center = c.centroid();
    let target = Rect::new(center.x - vw / 2.0, center.y - vh / 2.0, vw, vh).clamp_inside(bounds);

    let start = (c.first_t - cfg.lead_in).max(0.0);
    let end = (c.last_t + cfg.hold_after).min(duration.max(0.001));

    ZoomSegment {
        id: format!("auto-{}", idx + 1),
        range: TimeRange::new(start, end),
        transition_in: cfg.transition,
        transition_out: cfg.transition,
        target,
        easing: aperture_core::Easing::EaseInOut,
        auto: true,
    }
}

/// Resolve overlapping / adjacent segments.
///
/// Two segments are only *merged* into one hold when they are close enough in
/// space that the combined viewport is still a real zoom (its union stays under
/// a fraction of the frame). Segments that are temporally adjacent but far apart
/// on screen are kept **separate** — the camera should travel between the two
/// locations, not zoom out to show both (which, for spread-out clicks, collapses
/// to the whole frame and looks like no zoom at all). Overlapping time ranges of
/// unmerged segments are split so they play sequentially.
fn merge_adjacent(segments: &mut Vec<ZoomSegment>, cfg: &AutoZoomConfig, source: Size) {
    if segments.len() < 2 {
        return;
    }
    let bounds = source.as_rect();
    // Only fuse two neighbouring clusters into one hold when the combined
    // viewport stays a punchy zoom (<= 55% of the frame ≈ 1.8×+). Clusters far
    // enough apart that fusing would zoom out are instead left separate, so the
    // camera *pans* between them at full zoom rather than settling on a
    // zoomed-out compromise centre where the user never actually clicked.
    let max_w = source.width as f64 * 0.55;
    let max_h = source.height as f64 * 0.55;

    let mut merged: Vec<ZoomSegment> = Vec::with_capacity(segments.len());
    for mut seg in segments.drain(..) {
        let mut do_merge = false;
        if let Some(prev) = merged.last() {
            if seg.range.start - prev.range.end <= cfg.min_gap_between {
                let u = union(prev.target, seg.target);
                do_merge = u.width <= max_w && u.height <= max_h;
            }
        }

        if do_merge {
            let prev = merged.last_mut().unwrap();
            prev.range.end = prev.range.end.max(seg.range.end);
            prev.target = union(prev.target, seg.target).clamp_inside(bounds);
            prev.transition_out = seg.transition_out;
        } else {
            // Keep separate; if the ranges overlap, split at the midpoint so the
            // camera moves cleanly from one hold to the next.
            if let Some(prev) = merged.last_mut() {
                if prev.range.end > seg.range.start {
                    let mid = (prev.range.end + seg.range.start) * 0.5;
                    prev.range.end = mid;
                    seg.range.start = mid;
                }
            }
            merged.push(seg);
        }
    }
    *segments = merged;
}

/// Smallest rect containing both inputs.
fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let r = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect::new(x, y, r - x, bottom - y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aperture_core::MouseButton;

    fn click(t: f64, x: f64, y: f64) -> InputEvent {
        InputEvent::MouseDown {
            t,
            pos: Point::new(x, y),
            button: MouseButton::Left,
        }
    }

    fn key(t: f64) -> InputEvent {
        InputEvent::KeyDown {
            t,
            key: "char".into(),
        }
    }

    fn stream_with(events: Vec<InputEvent>, duration: f64) -> EventStream {
        let mut s = EventStream::new(1920, 1080, duration);
        s.events = events;
        s.sort();
        s
    }

    #[test]
    fn no_events_yields_no_zooms() {
        let s = stream_with(vec![], 10.0);
        assert!(generate(&s, &AutoZoomConfig::default()).is_empty());
    }

    #[test]
    fn nearby_clicks_merge_into_one_segment() {
        let s = stream_with(
            vec![
                click(2.0, 500.0, 400.0),
                click(2.3, 520.0, 410.0),
                click(2.6, 505.0, 395.0),
            ],
            10.0,
        );
        let segs = generate(&s, &AutoZoomConfig::default());
        assert_eq!(segs.len(), 1, "clustered clicks should be a single hold");
        let z = &segs[0];
        assert!(z.range.start < 2.0 && z.range.end > 2.6);
        // Viewport should be centered near the clicks and smaller than source.
        assert!(z.target.width < 1920.0);
        assert!(z.target.contains(Point::new(510.0, 402.0)));
    }

    #[test]
    fn distant_click_bursts_make_separate_segments() {
        let s = stream_with(
            vec![
                click(1.0, 200.0, 200.0),
                click(1.2, 210.0, 190.0),
                click(6.0, 1700.0, 950.0),
                click(6.2, 1710.0, 940.0),
            ],
            10.0,
        );
        let segs = generate(&s, &AutoZoomConfig::default());
        assert_eq!(segs.len(), 2);
        assert!(segs[0].target.center().x < segs[1].target.center().x);
    }

    #[test]
    fn viewport_stays_within_source() {
        // Click in the extreme corner — viewport must be clamped in-bounds.
        let s = stream_with(vec![click(3.0, 1919.0, 1079.0)], 8.0);
        let segs = generate(&s, &AutoZoomConfig::default());
        let t = segs[0].target;
        assert!(t.x >= 0.0 && t.y >= 0.0);
        assert!(t.right() <= 1920.0 + 1e-6 && t.bottom() <= 1080.0 + 1e-6);
    }

    #[test]
    fn distant_clusters_close_in_time_do_not_collapse_to_full_frame() {
        // Two click bursts ~1s apart but in opposite regions of the screen.
        let s = stream_with(
            vec![
                click(2.0, 300.0, 300.0),
                click(2.2, 320.0, 310.0),
                click(3.0, 1600.0, 900.0),
                click(3.2, 1620.0, 910.0),
            ],
            8.0,
        );
        let segs = generate(&s, &AutoZoomConfig::default());
        assert!(segs.len() >= 2, "distant clusters should not merge into one");
        for z in &segs {
            assert!(
                z.target.width < 1920.0 && z.target.height < 1080.0,
                "each segment must stay zoomed in, got {:?}",
                z.target
            );
        }
        // Ranges must not overlap after splitting.
        for w in segs.windows(2) {
            assert!(w[0].range.end <= w[1].range.start + 1e-6);
        }
    }

    #[test]
    fn typing_holds_the_zoom_at_the_click_location() {
        // Click into a field, then type for ~4s without clicking again. The hold
        // must span the typing, not expire ~1.1s after the single click.
        let mut events = vec![click(2.0, 500.0, 400.0)];
        let mut t = 2.5;
        while t <= 6.0 {
            events.push(key(t));
            t += 0.25;
        }
        let s = stream_with(events, 10.0);
        let segs = generate(&s, &AutoZoomConfig::default());
        assert_eq!(segs.len(), 1, "a click then typing is one continuous hold");
        let z = &segs[0];
        assert!(
            z.range.end > 6.0,
            "zoom must stay held through typing; ended at {}",
            z.range.end
        );
        assert!(z.target.width < 1920.0, "must stay zoomed in");
        assert!(z.target.contains(Point::new(500.0, 400.0)));
    }

    #[test]
    fn typing_without_a_prior_click_anchors_to_the_cursor() {
        // No click; the cursor rests at a spot, then the user types there.
        let mut events = vec![InputEvent::Move {
            t: 1.0,
            pos: Point::new(800.0, 600.0),
        }];
        let mut t = 2.0;
        while t <= 4.0 {
            events.push(key(t));
            t += 0.25;
        }
        let s = stream_with(events, 8.0);
        let segs = generate(&s, &AutoZoomConfig::default());
        assert_eq!(segs.len(), 1);
        assert!(segs[0].target.contains(Point::new(800.0, 600.0)));
    }

    #[test]
    fn off_screen_clicks_are_ignored() {
        // A click on another monitor (x beyond the captured 1920 frame) must
        // not create a zoom.
        let s = stream_with(
            vec![click(2.0, 500.0, 400.0), click(2.3, 5000.0, 400.0)],
            8.0,
        );
        let segs = generate(&s, &AutoZoomConfig::default());
        assert_eq!(segs.len(), 1, "off-screen click should be dropped");
        assert!(segs[0].target.right() <= 1920.0 + 1e-6);
    }

    #[test]
    fn generated_segments_are_valid_ranges() {
        let s = stream_with(vec![click(2.0, 800.0, 500.0), click(5.0, 300.0, 300.0)], 12.0);
        for seg in generate(&s, &AutoZoomConfig::default()) {
            assert!(seg.range.end > seg.range.start);
            assert!(seg.auto);
        }
    }
}
