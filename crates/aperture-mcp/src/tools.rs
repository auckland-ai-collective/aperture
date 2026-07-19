//! Tool definitions and handlers for the Aperture MCP server.
//!
//! Every tool maps onto the same shared operations the CLI uses
//! (`aperture_project`), so an agent and a human get identical behavior.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use aperture_autozoom::AutoZoomConfig;
use aperture_capture::{CaptureTarget, RecordingSession};
use aperture_core::Project;
use aperture_project as ops;
use serde_json::{json, Value};

/// The advertised tool list (JSON Schema per MCP `tools/list`).
pub fn list() -> Value {
    json!({ "tools": [
        tool("aperture_record",
            "Record the screen and input events into a new Aperture project for a fixed duration, then auto-generate zooms.",
            json!({
                "type": "object",
                "properties": {
                    "out_dir": {"type": "string", "description": "Project directory to create.", "default": "aperture-project"},
                    "duration_secs": {"type": "number", "description": "How long to record."},
                    "region": {"type": "string", "description": "Optional 'x,y,w,h' region; default full screen."},
                    "window": {"type": "string", "description": "Optional exact window title to capture."},
                    "fps": {"type": "number", "default": 60},
                    "autozoom": {"type": "boolean", "default": true},
                    "mic": {"description": "Record the microphone: a device name, or true for the system default.", "type": ["string", "boolean"]},
                    "system_audio": {"type": "boolean", "description": "Also capture system/desktop audio (loopback).", "default": false}
                },
                "required": ["duration_secs"]
            })),
        tool("aperture_info",
            "Summarize an Aperture project (source, zooms, redactions, output, validation).",
            project_only()),
        tool("aperture_autozoom",
            "Regenerate the automatic zoom timeline from the recorded input events.",
            with_project(json!({
                "zoom": {"type": "number", "description": "Target zoom factor.", "default": 2.0}
            }), &[])),
        tool("aperture_add_zoom",
            "Add a manual zoom region.",
            with_project(json!({
                "start": {"type": "number"},
                "end": {"type": "number"},
                "rect": {"type": "string", "description": "Focus rect 'x,y,w,h' in source pixels."}
            }), &["start", "end", "rect"])),
        tool("aperture_add_redaction",
            "Add a redaction that blurs/pixelates/blacks a source region. It is applied before zoom so it survives pan/zoom.",
            with_project(json!({
                "rect": {"type": "string", "description": "Region 'x,y,w,h' in source pixels."},
                "style": {"type": "string", "enum": ["blur", "pixelate", "black"], "default": "blur"},
                "start": {"type": "number", "description": "Optional window start (s)."},
                "end": {"type": "number", "description": "Optional window end (s)."}
            }), &["rect"])),
        tool("aperture_set_aspect",
            "Set output aspect ratio; zoom targets re-fit automatically at render.",
            with_project(json!({
                "aspect": {"type": "string", "enum": ["landscape", "portrait", "square"]}
            }), &["aspect"])),
        tool("aperture_set_background",
            "Set the background style.",
            with_project(json!({
                "background": {"type": "string", "description": "none | solid:#hex | gradient:#a,#b"}
            }), &["background"])),
        tool("aperture_export",
            "Render the project to a polished MP4 via ffmpeg.",
            with_project(json!({
                "out": {"type": "string", "default": "export.mp4"}
            }), &[])),
        tool("aperture_render_command",
            "Return the exact ffmpeg command Export would run, without rendering.",
            with_project(json!({
                "out": {"type": "string", "default": "export.mp4"}
            }), &[])),
    ]})
}

fn tool(name: &str, desc: &str, schema: Value) -> Value {
    json!({ "name": name, "description": desc, "inputSchema": schema })
}

fn project_only() -> Value {
    json!({
        "type": "object",
        "properties": { "project": project_prop() },
        "required": ["project"]
    })
}

fn project_prop() -> Value {
    json!({"type": "string", "description": "Path to a project file or its directory.", "default": "aperture-project"})
}

fn with_project(mut extra: Value, extra_required: &[&str]) -> Value {
    if let Some(props) = extra.as_object_mut() {
        props.insert("project".into(), project_prop());
    }
    let mut required: Vec<Value> = vec![Value::String("project".into())];
    required.extend(extra_required.iter().map(|s| Value::String(s.to_string())));
    json!({ "type": "object", "properties": extra, "required": required })
}

/// Dispatch a `tools/call`. Returns the human-readable result text.
pub fn call(name: &str, args: &Value) -> Result<String> {
    match name {
        "aperture_record" => record(args),
        "aperture_info" => info(args),
        "aperture_autozoom" => autozoom(args),
        "aperture_add_zoom" => add_zoom(args),
        "aperture_add_redaction" => add_redaction(args),
        "aperture_set_aspect" => set_aspect(args),
        "aperture_set_background" => set_background(args),
        "aperture_export" => export(args),
        "aperture_render_command" => render_command(args),
        other => bail!("unknown tool '{other}'"),
    }
}

// --- argument helpers ------------------------------------------------------

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string argument '{key}'"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn num_arg(args: &Value, key: &str) -> Result<f64> {
    args.get(key)
        .and_then(Value::as_f64)
        .with_context(|| format!("missing number argument '{key}'"))
}

fn project_path(args: &Value) -> PathBuf {
    PathBuf::from(opt_str(args, "project").unwrap_or("aperture-project"))
}

fn load(args: &Value) -> Result<(Project, PathBuf, PathBuf)> {
    let (file, base) = ops::locate(&project_path(args));
    let project =
        Project::load(&file).with_context(|| format!("loading project {}", file.display()))?;
    Ok((project, file, base))
}

// --- handlers --------------------------------------------------------------

fn record(args: &Value) -> Result<String> {
    let out = PathBuf::from(opt_str(args, "out_dir").unwrap_or("aperture-project"));
    let duration = num_arg(args, "duration_secs")?;
    if duration <= 0.0 {
        bail!("duration_secs must be positive");
    }
    let fps = args.get("fps").and_then(Value::as_f64).unwrap_or(60.0);
    let do_autozoom = args.get("autozoom").and_then(Value::as_bool).unwrap_or(true);

    std::fs::create_dir_all(&out)?;
    let video = out.join("raw.mp4");
    let events = out.join("events.json");

    let target = match (opt_str(args, "region"), opt_str(args, "window")) {
        (Some(r), _) => CaptureTarget::Region(ops::parse_rect(r)?),
        (_, Some(w)) => CaptureTarget::Window(w.to_string()),
        _ => CaptureTarget::FullScreen,
    };

    // Audio: `mic` names an input device ("" or true = default); `system_audio`
    // toggles desktop-sound (loopback) capture. All optional; default silent.
    let mic = match args.get("mic") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Bool(true)) => Some(String::new()),
        _ => None,
    };
    let audio = aperture_capture::AudioSettings {
        mic,
        system_audio: args.get("system_audio").and_then(Value::as_bool).unwrap_or(false),
    };

    let session = RecordingSession::start(target, &video, &events, fps, audio)?;
    std::thread::sleep(Duration::from_secs_f64(duration));
    let (mut source, _stream) = session.stop()?;
    source.video_path = PathBuf::from("raw.mp4");
    source.events_path = Some(PathBuf::from("events.json"));
    source.audio_paths = source
        .audio_paths
        .iter()
        .filter_map(|p| p.file_name().map(PathBuf::from))
        .collect();

    let name = out
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("aperture")
        .to_string();
    let mut project = Project::new(name, source);

    let mut zooms = 0;
    if do_autozoom {
        zooms = ops::regenerate_autozoom(&mut project, &out, &AutoZoomConfig::default())?;
    }
    let file = out.join("project.aperture");
    project.save(&file)?;

    Ok(format!(
        "Recorded {:.1}s @ {:.0}fps ({}×{}). Project saved to {} with {} auto-zoom segment(s).",
        project.source.duration,
        project.source.fps,
        project.source.size.width,
        project.source.size.height,
        file.display(),
        zooms
    ))
}

fn info(args: &Value) -> Result<String> {
    let (project, file, _base) = load(args)?;
    let s = project.output.size();
    let summary = json!({
        "name": project.name,
        "file": file.display().to_string(),
        "source": {
            "width": project.source.size.width,
            "height": project.source.size.height,
            "fps": project.source.fps,
            "duration": project.source.duration,
        },
        "zooms": project.zooms.len(),
        "auto_zooms": project.zooms.iter().filter(|z| z.auto).count(),
        "redactions": project.redactions.len(),
        "output": {
            "aspect": format!("{:?}", project.output.aspect),
            "width": s.width, "height": s.height, "fps": project.output.fps,
        },
        "problems": project.validate(),
    });
    Ok(serde_json::to_string_pretty(&summary)?)
}

fn autozoom(args: &Value) -> Result<String> {
    let (mut project, file, base) = load(args)?;
    let zoom = args.get("zoom").and_then(Value::as_f64).unwrap_or(2.0);
    let cfg = AutoZoomConfig {
        zoom,
        ..Default::default()
    };
    let n = ops::regenerate_autozoom(&mut project, &base, &cfg)?;
    project.save(&file)?;
    Ok(format!("Generated {n} auto-zoom segment(s)."))
}

fn add_zoom(args: &Value) -> Result<String> {
    let (mut project, file, _base) = load(args)?;
    let range = aperture_core::TimeRange::new(num_arg(args, "start")?, num_arg(args, "end")?);
    let rect = ops::parse_rect(str_arg(args, "rect")?)?;
    let id = ops::add_zoom(&mut project, range, rect);
    project.save(&file)?;
    Ok(format!("Added zoom '{id}'."))
}

fn add_redaction(args: &Value) -> Result<String> {
    let (mut project, file, _base) = load(args)?;
    let rect = ops::parse_rect(str_arg(args, "rect")?)?;
    let style = ops::parse_redaction_style(opt_str(args, "style").unwrap_or("blur"))?;
    let window = match (args.get("start").and_then(Value::as_f64), args.get("end").and_then(Value::as_f64)) {
        (Some(a), Some(b)) => Some(aperture_core::TimeRange::new(a, b)),
        (None, None) => None,
        _ => bail!("redaction window needs both 'start' and 'end'"),
    };
    let id = ops::add_redaction(&mut project, rect, style, window);
    project.save(&file)?;
    Ok(format!("Added redaction '{id}'."))
}

fn set_aspect(args: &Value) -> Result<String> {
    let (mut project, file, _base) = load(args)?;
    project.output.aspect = ops::parse_aspect(str_arg(args, "aspect")?)?;
    project.save(&file)?;
    let s = project.output.size();
    Ok(format!("Aspect set ({}×{}).", s.width, s.height))
}

fn set_background(args: &Value) -> Result<String> {
    let (mut project, file, _base) = load(args)?;
    project.style.background = ops::parse_background(str_arg(args, "background")?)?;
    project.save(&file)?;
    Ok("Background updated.".to_string())
}

fn export(args: &Value) -> Result<String> {
    let (project, _file, base) = load(args)?;
    let out = opt_str(args, "out").unwrap_or("export.mp4");
    let resolved = ops::with_resolved_paths(&project, &base);
    aperture_render::export(&resolved, out)?;
    Ok(format!("Exported {out}."))
}

fn render_command(args: &Value) -> Result<String> {
    let (project, _file, base) = load(args)?;
    let out = opt_str(args, "out").unwrap_or("export.mp4");
    let resolved = ops::with_resolved_paths(&project, &base);
    Ok(aperture_render::dry_run_command(&resolved, out))
}
