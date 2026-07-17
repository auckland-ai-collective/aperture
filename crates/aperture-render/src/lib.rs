//! `aperture-render` — the offline compositor.
//!
//! Takes a non-destructive [`Project`] and produces a polished video by
//! generating an ffmpeg filter graph (see [`filtergraph`]) and invoking ffmpeg.
//! The GPU/wgpu compositor described in the spec replaces the ffmpeg backend
//! later behind this same [`export`] surface; the project model and the
//! camera-path math ([`viewport`]) are already backend-agnostic.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use aperture_core::Project;

pub mod filtergraph;
pub mod viewport;

pub use filtergraph::{build_command, build_graph, RenderCommand};
pub use viewport::{crop_expressions, fit_to_source_aspect};

/// Render `project` to `output` (an `.mp4`), running ffmpeg to completion.
pub fn export(project: &Project, output: impl AsRef<Path>) -> Result<()> {
    let output = output.as_ref();
    let problems = project.validate();
    if !problems.is_empty() {
        bail!("project is invalid:\n  - {}", problems.join("\n  - "));
    }
    if !project.source.video_path.exists() {
        bail!(
            "source video not found: {}",
            project.source.video_path.display()
        );
    }

    let cmd = build_command(project, &output.display().to_string());
    tracing::debug!(args = ?cmd.args, "invoking ffmpeg");

    let status = Command::new("ffmpeg")
        .args(&cmd.args)
        .status()
        .context("failed to launch ffmpeg — is it on PATH?")?;

    if !status.success() {
        bail!("ffmpeg render failed (exit {:?})", status.code());
    }
    Ok(())
}

/// Print the ffmpeg command that `export` would run, without running it.
pub fn dry_run_command(project: &Project, output: &str) -> String {
    let cmd = build_command(project, output);
    let mut s = String::from("ffmpeg");
    for a in &cmd.args {
        if a.contains(' ') || a.contains('[') {
            s.push_str(&format!(" \"{a}\""));
        } else {
            s.push(' ');
            s.push_str(a);
        }
    }
    s
}
