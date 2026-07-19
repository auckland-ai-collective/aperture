//! `aperture-project` — shared, headless project-editing operations.
//!
//! Both the CLI and the MCP server drive Aperture through these functions, so
//! automation via a terminal and automation via an agent stay in lockstep.
//! Nothing here does capture or rendering; it edits the non-destructive model
//! and orchestrates the auto-zoom engine.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use aperture_autozoom::AutoZoomConfig;
use aperture_core::{
    Aspect, Background, EventStream, Project, Rect, Redaction, RedactionStyle, TimeRange,
    ZoomSegment,
};

/// Parse `"x,y,w,h"` into a [`Rect`].
pub fn parse_rect(s: &str) -> Result<Rect> {
    let parts: Vec<f64> = s
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .with_context(|| format!("invalid rect '{s}' (want x,y,w,h)"))?;
    if parts.len() != 4 {
        bail!("rect '{s}' must have 4 comma-separated numbers: x,y,w,h");
    }
    Ok(Rect::new(parts[0], parts[1], parts[2], parts[3]))
}

/// Parse `"start:end"` (seconds) into a [`TimeRange`].
pub fn parse_range(s: &str) -> Result<TimeRange> {
    let (a, b) = s
        .split_once(':')
        .with_context(|| format!("invalid range '{s}' (want start:end)"))?;
    Ok(TimeRange::new(a.trim().parse()?, b.trim().parse()?))
}

pub fn parse_redaction_style(s: &str) -> Result<RedactionStyle> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "blur" => RedactionStyle::Blur,
        "pixelate" | "pixel" | "mosaic" => RedactionStyle::Pixelate,
        "black" | "block" => RedactionStyle::Black,
        other => bail!("unknown redaction style '{other}' (blur|pixelate|black)"),
    })
}

pub fn parse_aspect(s: &str) -> Result<Aspect> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "landscape" | "16:9" | "wide" => Aspect::Landscape,
        "portrait" | "9:16" | "vertical" => Aspect::Portrait,
        "square" | "1:1" => Aspect::Square,
        other => bail!("unknown aspect '{other}' (landscape|portrait|square)"),
    })
}

/// Parse `none | solid:#hex | gradient:#a,#b`.
pub fn parse_background(s: &str) -> Result<Background> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return Ok(Background::None);
    }
    if let Some(rest) = s.strip_prefix("solid:") {
        return Ok(Background::Solid {
            color: rest.trim().to_string(),
        });
    }
    if let Some(rest) = s.strip_prefix("gradient:") {
        let (from, to) = rest
            .split_once(',')
            .context("gradient wants two colors: gradient:#a,#b")?;
        return Ok(Background::Gradient {
            from: from.trim().to_string(),
            to: to.trim().to_string(),
        });
    }
    bail!("unknown background '{s}' (none | solid:#hex | gradient:#a,#b)")
}

fn next_id(prefix: &str, existing: usize) -> String {
    format!("{prefix}{}", existing + 1)
}

/// Regenerate the automatic zoom timeline from the recorded event stream.
/// Manual (non-auto) segments are preserved. Returns the number created.
pub fn regenerate_autozoom(
    project: &mut Project,
    base: &Path,
    cfg: &AutoZoomConfig,
) -> Result<usize> {
    let stream = load_events(project, base)?;
    project.zooms.retain(|z| !z.auto);
    let generated = aperture_autozoom::generate(&stream, cfg);
    let n = generated.len();
    project.zooms.extend(generated);
    project.sort_zooms();
    Ok(n)
}

/// Load the event stream referenced by a project (path resolved against `base`).
pub fn load_events(project: &Project, base: &Path) -> Result<EventStream> {
    let path = project
        .source
        .events_path
        .as_ref()
        .context("project has no recorded event stream")?;
    let resolved = resolve(base, path);
    let s = std::fs::read_to_string(&resolved)
        .with_context(|| format!("reading events {}", resolved.display()))?;
    Ok(serde_json::from_str(&s)?)
}

/// Add a manual zoom segment; returns its id.
pub fn add_zoom(project: &mut Project, range: TimeRange, target: Rect) -> String {
    let id = next_id("z", project.zooms.len());
    project.zooms.push(ZoomSegment {
        id: id.clone(),
        range,
        transition_in: 0.4,
        transition_out: 0.4,
        target,
        easing: aperture_core::Easing::EaseInOut,
        auto: false,
    });
    project.sort_zooms();
    id
}

/// Add a redaction region; returns its id.
pub fn add_redaction(
    project: &mut Project,
    region: Rect,
    style: RedactionStyle,
    window: Option<TimeRange>,
) -> String {
    let id = next_id("r", project.redactions.len());
    project.redactions.push(Redaction {
        id: id.clone(),
        region,
        style,
        window,
    });
    id
}

/// Resolve a possibly-relative resource path against the project's directory.
pub fn resolve(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Clone the project with source paths resolved against `base`, ready for the
/// renderer.
pub fn with_resolved_paths(project: &Project, base: &Path) -> Project {
    let mut p = project.clone();
    p.source.video_path = resolve(base, &p.source.video_path);
    if let Some(ev) = &p.source.events_path {
        p.source.events_path = Some(resolve(base, ev));
    }
    p.source.audio_paths = p
        .source
        .audio_paths
        .iter()
        .map(|a| resolve(base, a))
        .collect();
    p
}

/// Resolve a project path argument (a project file or its directory) into the
/// `(project_file, base_dir)` pair.
pub fn locate(path: &Path) -> (PathBuf, PathBuf) {
    let file = if path.is_dir() {
        path.join("project.aperture")
    } else {
        path.to_path_buf()
    };
    let base = file
        .parent()
        .map(|b| b.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    (file, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rect_and_range() {
        let r = parse_rect("10, 20, 300, 400").unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (10.0, 20.0, 300.0, 400.0));
        assert!(parse_rect("1,2,3").is_err());
        let t = parse_range("1.5:4").unwrap();
        assert_eq!((t.start, t.end), (1.5, 4.0));
    }

    #[test]
    fn style_and_aspect_aliases() {
        assert!(matches!(
            parse_redaction_style("mosaic").unwrap(),
            RedactionStyle::Pixelate
        ));
        assert!(matches!(parse_aspect("9:16").unwrap(), Aspect::Portrait));
    }

    #[test]
    fn parses_backgrounds() {
        assert!(matches!(parse_background("none").unwrap(), Background::None));
        assert!(matches!(
            parse_background("solid:#101014").unwrap(),
            Background::Solid { .. }
        ));
        assert!(matches!(
            parse_background("gradient:#000,#fff").unwrap(),
            Background::Gradient { .. }
        ));
        assert!(parse_background("weird").is_err());
    }
}
