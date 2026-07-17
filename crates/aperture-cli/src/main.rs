//! `aperture` — the automation-first command-line interface.
//!
//! Everything the app does is available here as a scriptable command:
//! record, auto-zoom, redact, restyle, and export. The MCP server exposes the
//! same operations to agents.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aperture_autozoom::AutoZoomConfig;
use aperture_capture::{CaptureTarget, RecordingSession};
use aperture_core::Project;
use aperture_project as ops;
use clap::{Args, Parser, Subcommand};

const PROJECT_FILE: &str = "project.aperture";

#[derive(Parser)]
#[command(name = "aperture", version, about = "Automation-first screen recorder")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Record the screen (+ input events) into a new project.
    Record(RecordArgs),
    /// (Re)generate the automatic zoom timeline from recorded input.
    Autozoom(AutozoomArgs),
    /// Add a manual zoom region.
    Zoom(ZoomArgs),
    /// Add a redaction region (survives pan/zoom).
    Redact(RedactArgs),
    /// Set the output aspect ratio (landscape|portrait|square).
    Aspect(AspectArgs),
    /// Set the background style (none|solid:#hex|gradient:#a,#b).
    Background(BackgroundArgs),
    /// Render the project to a polished MP4.
    Export(ExportArgs),
    /// Print the ffmpeg command that Export would run (no render).
    RenderCommand(ExportArgs),
    /// Show a summary of a project.
    Info(ProjectArg),
}

#[derive(Args)]
struct RecordArgs {
    /// Output project directory (created if missing).
    #[arg(short, long, default_value = "aperture-project")]
    out: PathBuf,
    /// Capture a region "x,y,w,h" instead of the full screen.
    #[arg(long)]
    region: Option<String>,
    /// Capture a single window by exact title.
    #[arg(long)]
    window: Option<String>,
    /// Capture frame rate.
    #[arg(long, default_value_t = 60.0)]
    fps: f64,
    /// Record for a fixed number of seconds instead of until Enter is pressed.
    #[arg(long)]
    duration: Option<f64>,
    /// Skip auto-zoom generation after recording.
    #[arg(long)]
    no_autozoom: bool,
}

#[derive(Args)]
struct AutozoomArgs {
    #[command(flatten)]
    project: ProjectArg,
    /// Target zoom factor at holds.
    #[arg(long, default_value_t = 2.0)]
    zoom: f64,
}

#[derive(Args)]
struct ZoomArgs {
    #[command(flatten)]
    project: ProjectArg,
    /// Time range "start:end" in seconds.
    #[arg(long)]
    at: String,
    /// Focus rect "x,y,w,h" in source pixels.
    #[arg(long)]
    rect: String,
}

#[derive(Args)]
struct RedactArgs {
    #[command(flatten)]
    project: ProjectArg,
    /// Region "x,y,w,h" in source pixels.
    #[arg(long)]
    rect: String,
    /// Style: blur | pixelate | black.
    #[arg(long, default_value = "blur")]
    style: String,
    /// Optional time window "start:end" (default: whole clip).
    #[arg(long)]
    window: Option<String>,
}

#[derive(Args)]
struct AspectArgs {
    /// landscape | portrait | square
    value: String,
    #[command(flatten)]
    project: ProjectArg,
}

#[derive(Args)]
struct BackgroundArgs {
    /// none | solid:#101014 | gradient:#1e1b4b,#4c1d95
    value: String,
    #[command(flatten)]
    project: ProjectArg,
}

#[derive(Args)]
struct ExportArgs {
    #[command(flatten)]
    project: ProjectArg,
    /// Output file.
    #[arg(short, long, default_value = "export.mp4")]
    out: PathBuf,
}

#[derive(Args, Clone)]
struct ProjectArg {
    /// Path to a project file or its directory.
    #[arg(default_value = "aperture-project")]
    path: PathBuf,
}

impl ProjectArg {
    /// Resolve to the project file path and its base directory.
    fn resolve(&self) -> Result<(PathBuf, PathBuf)> {
        let p = &self.path;
        let file = if p.is_dir() {
            p.join(PROJECT_FILE)
        } else {
            p.clone()
        };
        let base = file
            .parent()
            .map(|b| b.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Ok((file, base))
    }

    fn load(&self) -> Result<(Project, PathBuf, PathBuf)> {
        let (file, base) = self.resolve()?;
        let project = Project::load(&file)
            .with_context(|| format!("loading project {}", file.display()))?;
        Ok((project, file, base))
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Record(a) => record(a),
        Command::Autozoom(a) => autozoom(a),
        Command::Zoom(a) => zoom(a),
        Command::Redact(a) => redact(a),
        Command::Aspect(a) => aspect(a),
        Command::Background(a) => background(a),
        Command::Export(a) => export(a),
        Command::RenderCommand(a) => render_command(a),
        Command::Info(a) => info(a),
    }
}

fn record(a: RecordArgs) -> Result<()> {
    std::fs::create_dir_all(&a.out)
        .with_context(|| format!("creating project dir {}", a.out.display()))?;
    let video = a.out.join("raw.mp4");
    let events = a.out.join("events.json");

    let target = match (&a.region, &a.window) {
        (Some(r), _) => CaptureTarget::Region(ops::parse_rect(r)?),
        (_, Some(w)) => CaptureTarget::Window(w.clone()),
        _ => CaptureTarget::FullScreen,
    };

    println!("● Recording… (target: {})", describe_target(&target));
    let session = RecordingSession::start(target, &video, &events, a.fps)?;

    match a.duration {
        Some(secs) => {
            println!("  recording for {secs:.1}s");
            std::thread::sleep(std::time::Duration::from_secs_f64(secs));
        }
        None => {
            print!("  press Enter to stop… ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).ok();
        }
    }

    let (mut source, _stream) = session.stop().context("stopping recording")?;
    // Store paths relative to the project directory for portability.
    source.video_path = PathBuf::from("raw.mp4");
    source.events_path = Some(PathBuf::from("events.json"));

    let mut project = Project::new(project_name(&a.out), source);

    if !a.no_autozoom {
        let cfg = AutoZoomConfig::default();
        let n = ops::regenerate_autozoom(&mut project, &a.out, &cfg)?;
        println!("  generated {n} auto-zoom segment(s)");
    }

    let file = a.out.join(PROJECT_FILE);
    project.save(&file)?;
    println!(
        "✔ Saved project → {}\n  duration {:.1}s @ {:.0}fps, {}×{}",
        file.display(),
        project.source.duration,
        project.source.fps,
        project.source.size.width,
        project.source.size.height
    );
    Ok(())
}

fn autozoom(a: AutozoomArgs) -> Result<()> {
    let (mut project, file, base) = a.project.load()?;
    let cfg = AutoZoomConfig {
        zoom: a.zoom,
        ..Default::default()
    };
    let n = ops::regenerate_autozoom(&mut project, &base, &cfg)?;
    project.save(&file)?;
    println!("✔ {n} auto-zoom segment(s) written to {}", file.display());
    Ok(())
}

fn zoom(a: ZoomArgs) -> Result<()> {
    let (mut project, file, _base) = a.project.load()?;
    let range = ops::parse_range(&a.at)?;
    let rect = ops::parse_rect(&a.rect)?;
    let id = ops::add_zoom(&mut project, range, rect);
    project.save(&file)?;
    println!("✔ added zoom '{id}' [{:.2}s–{:.2}s]", range.start, range.end);
    Ok(())
}

fn redact(a: RedactArgs) -> Result<()> {
    let (mut project, file, _base) = a.project.load()?;
    let rect = ops::parse_rect(&a.rect)?;
    let style = ops::parse_redaction_style(&a.style)?;
    let window = a.window.as_deref().map(ops::parse_range).transpose()?;
    let id = ops::add_redaction(&mut project, rect, style, window);
    project.save(&file)?;
    println!("✔ added redaction '{id}' ({})", a.style);
    Ok(())
}

fn aspect(a: AspectArgs) -> Result<()> {
    let (mut project, file, _base) = a.project.load()?;
    project.output.aspect = ops::parse_aspect(&a.value)?;
    project.save(&file)?;
    let s = project.output.size();
    println!("✔ aspect set to {} ({}×{})", a.value, s.width, s.height);
    Ok(())
}

fn background(a: BackgroundArgs) -> Result<()> {
    let (mut project, file, _base) = a.project.load()?;
    project.style.background = ops::parse_background(&a.value)?;
    project.save(&file)?;
    println!("✔ background set to {}", a.value);
    Ok(())
}

fn export(a: ExportArgs) -> Result<()> {
    let (project, _file, base) = a.project.load()?;
    let resolved = ops::with_resolved_paths(&project, &base);
    println!("● Rendering {} → {}…", project.name, a.out.display());
    aperture_render::export(&resolved, &a.out)?;
    println!("✔ Exported {}", a.out.display());
    Ok(())
}

fn render_command(a: ExportArgs) -> Result<()> {
    let (project, _file, base) = a.project.load()?;
    let resolved = ops::with_resolved_paths(&project, &base);
    println!("{}", aperture_render::dry_run_command(&resolved, &a.out.display().to_string()));
    Ok(())
}

fn info(a: ProjectArg) -> Result<()> {
    let (project, file, _base) = a.load()?;
    let s = project.output.size();
    println!("Project: {}", project.name);
    println!("  file:       {}", file.display());
    println!("  source:     {} ({}×{} @ {:.0}fps, {:.1}s)",
        project.source.video_path.display(),
        project.source.size.width, project.source.size.height,
        project.source.fps, project.source.duration);
    println!("  zooms:      {} ({} auto)",
        project.zooms.len(),
        project.zooms.iter().filter(|z| z.auto).count());
    println!("  redactions: {}", project.redactions.len());
    println!("  output:     {:?} {}×{} @ {:.0}fps {:?}",
        project.output.aspect, s.width, s.height, project.output.fps, project.output.codec);
    let problems = project.validate();
    if problems.is_empty() {
        println!("  status:     ok");
    } else {
        println!("  status:     {} problem(s):", problems.len());
        for p in problems {
            println!("    - {p}");
        }
    }
    Ok(())
}

// --- helpers ---------------------------------------------------------------

fn describe_target(t: &CaptureTarget) -> String {
    match t {
        CaptureTarget::FullScreen => "full screen".into(),
        CaptureTarget::Region(r) => format!("region {}×{} @ ({},{})", r.width, r.height, r.x, r.y),
        CaptureTarget::Window(w) => format!("window '{w}'"),
    }
}

fn project_name(dir: &Path) -> String {
    dir.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("aperture")
        .to_string()
}
