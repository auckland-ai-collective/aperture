//! Build the ffmpeg `-filter_complex` graph and full command for a project.
//!
//! Pipeline order (matters for correctness):
//! 1. **Redaction** — applied to the raw source in source coordinates, so the
//!    obscured regions track the underlying pixels through every camera move
//!    (spec item 13.5).
//! 2. **Zoom/pan** — a time-varying `crop` (the virtual camera) then upscale.
//! 3. **Framing & styling** — background, padding, drop shadow, aspect fit.

use aperture_core::{Background, Codec, Project, Redaction, RedactionStyle};

use crate::viewport::zoom_expressions;

/// A ready-to-run ffmpeg invocation (arguments only; `ffmpeg` is the program).
#[derive(Debug, Clone)]
pub struct RenderCommand {
    pub args: Vec<String>,
}

fn even(v: f64) -> i64 {
    let mut n = v.round() as i64;
    if n % 2 != 0 {
        n += 1;
    }
    n.max(2)
}

/// Escape a commas-and-colons value for an unquoted filtergraph option.
fn esc(expr: &str) -> String {
    // Our expressions already escape commas as `\,`; colons don't appear.
    expr.to_string()
}

fn enable_clause(r: &Redaction) -> String {
    match &r.window {
        Some(w) => format!(":enable=between(t\\,{:.3}\\,{:.3})", w.start, w.end),
        None => String::new(),
    }
}

/// Build the redaction sub-chain, returning `(chain, out_label)`.
fn redaction_chain(project: &Project) -> (String, String) {
    if project.redactions.is_empty() {
        return (String::new(), "0:v".to_string());
    }
    let mut chain = String::new();
    let mut input = "0:v".to_string();
    for (i, r) in project.redactions.iter().enumerate() {
        // Clean, colon-free intermediate labels (an input ref like `0:v` must
        // never appear as a *created* label — the parser reserves `n:v`).
        let out = format!("red{i}");
        let a = format!("rsa{i}");
        let b = format!("rsb{i}");
        let (x, y, w, h) = (
            r.region.x as i64,
            r.region.y as i64,
            r.region.width.max(2.0) as i64,
            r.region.height.max(2.0) as i64,
        );
        let en = enable_clause(r);
        match r.style {
            RedactionStyle::Black => {
                chain += &format!(
                    "[{input}]drawbox=x={x}:y={y}:w={w}:h={h}:color=black:t=fill{en}[{out}];"
                );
            }
            RedactionStyle::Blur => {
                // boxblur's radius is bounded by the (subsampled) plane size:
                // for yuv420 chroma the max is ~min(w,h)/4. Scale to the region
                // and clamp so small redactions don't blow past the limit.
                let br = (w.min(h) / 4).clamp(1, 60);
                chain += &format!(
                    "[{input}]split[{a}][{b}];\
                     [{b}]crop={w}:{h}:{x}:{y},boxblur={br}:2[{b}c];\
                     [{a}][{b}c]overlay={x}:{y}{en}[{out}];"
                );
            }
            RedactionStyle::Pixelate => {
                let dw = (w / 12).max(1);
                let dh = (h / 12).max(1);
                chain += &format!(
                    "[{input}]split[{a}][{b}];\
                     [{b}]crop={w}:{h}:{x}:{y},scale={dw}:{dh},scale={w}:{h}:flags=neighbor[{b}c];\
                     [{a}][{b}c]overlay={x}:{y}{en}[{out}];"
                );
            }
        }
        input = out;
    }
    (chain, input)
}

/// A generated graph plus any extra ffmpeg inputs it needs (backgrounds etc.).
pub struct Graph {
    pub filter_complex: String,
    /// Extra input argument groups, appended after the source `-i`.
    pub extra_inputs: Vec<Vec<String>>,
}

/// Build the complete filter graph for a project. `fps` is the output frame
/// rate the camera animation is sampled against (the `zoompan` time base).
pub fn build_graph(project: &Project, fps: f64) -> Graph {
    let src = project.source.size;
    let out = project.output.size();
    let (sw, sh) = (src.width, src.height);
    let (out_w, out_h) = (out.width, out.height);

    let (red_chain, red_out) = redaction_chain(project);
    let zoom = zoom_expressions(project, fps);

    // Cap the camera-stage resolution: the zoomed frame only needs enough detail
    // to fill the output (with headroom for zoom), so rendering the zoompan stage
    // at min(source, 2×output height) keeps quality while making a 4K → 480p
    // preview fast. The window math stays in source pixels (zoompan reads `iw`).
    let cam_h = (out_h.saturating_mul(2)).min(sh).max(2);
    let cam_w = {
        let w = (cam_h as f64 * sw as f64 / sh as f64).round() as u32;
        w + (w & 1)
    };

    // Normalize the capture to a constant `fps` *before* zoompan. gdigrab often
    // delivers far fewer real frames than requested (e.g. ~16 of 60 on 4K) but
    // timestamps them across the true duration. zoompan with `d=1` emits one
    // output frame per *input* frame, and the camera path reads time as
    // `on/fps` (output frame index) — so without this the output collapses to
    // `input_frame_count / fps` seconds, playing the video fast-forward and
    // desyncing the wall-clock audio. The `fps` filter honours input timestamps
    // and duplicates frames to fill the real timeline, so `on` (hence `on/fps`)
    // spans the true duration.
    //
    // Virtual camera: `zoompan` re-evaluates z/x/y every output frame (unlike
    // `crop`, whose w/h are fixed at init), producing the animated zoom.
    let cam = format!(
        "[{red_out}]fps={fps},zoompan=z={}:x={}:y={}:d=1:s={cam_w}x{cam_h}:fps={fps},setsar=1[cam];",
        esc(&zoom.z),
        esc(&zoom.x),
        esc(&zoom.y),
    );

    let mut fc = String::new();
    fc.push_str(&red_chain);
    fc.push_str(&cam);

    let mut extra_inputs: Vec<Vec<String>> = Vec::new();

    match &project.style.background {
        Background::None => {
            // Cover the whole output frame; no padding/background.
            fc.push_str(&format!(
                "[cam]scale={out_w}:{out_h}:force_original_aspect_ratio=increase,\
                 crop={out_w}:{out_h},setsar=1,format=yuv420p[v]"
            ));
        }
        bg => {
            // Padding & fitted content on a background layer.
            let short = out_w.min(out_h) as f64;
            let mut pad = (short * project.style.padding).round();
            pad = pad.min(short / 2.0 - 4.0).max(0.0);
            let content_w = (out_w as f64 - 2.0 * pad).max(2.0);
            let content_h = (out_h as f64 - 2.0 * pad).max(2.0);
            let f = (content_w / sw as f64).min(content_h / sh as f64);
            let scaled_w = even(sw as f64 * f);
            let scaled_h = even(sh as f64 * f);
            let off_x = ((out_w as i64 - scaled_w) / 2).max(0);
            let off_y = ((out_h as i64 - scaled_h) / 2).max(0);

            extra_inputs.push(background_input(bg, out_w, out_h));

            fc.push_str(&format!("[cam]scale={scaled_w}:{scaled_h}[content];"));
            fc.push_str(&format!("[1:v]scale={out_w}:{out_h},setsar=1[bg];"));

            let shadow = project.style.shadow.clamp(0.0, 1.0);
            if shadow > 0.0 {
                let margin = (shadow * 28.0) as i64 + 10;
                let dy = (shadow * 10.0) as i64;
                let op = (shadow * 0.55).min(0.8);
                let bw = scaled_w + 2 * margin;
                let bh = scaled_h + 2 * margin;
                // Shadow input: opaque black box, padded transparent, blurred.
                extra_inputs.push(vec![
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    format!("color=c=black:s={scaled_w}x{scaled_h}"),
                ]);
                fc.push_str(&format!(
                    "[2:v]format=rgba,pad={bw}:{bh}:{margin}:{margin}:color=black@0,\
                     boxblur={}:1,colorchannelmixer=aa={op:.3}[shadow];",
                    (margin / 2).max(1)
                ));
                let s_x = off_x - margin;
                let s_y = off_y - margin + dy;
                fc.push_str(&format!("[bg][shadow]overlay={s_x}:{s_y}[bg2];"));
                fc.push_str(&format!(
                    "[bg2][content]overlay={off_x}:{off_y}:shortest=1,format=yuv420p[v]"
                ));
            } else {
                fc.push_str(&format!(
                    "[bg][content]overlay={off_x}:{off_y}:shortest=1,format=yuv420p[v]"
                ));
            }
        }
    }

    Graph {
        filter_complex: fc,
        extra_inputs,
    }
}

fn background_input(bg: &Background, w: u32, h: u32) -> Vec<String> {
    match bg {
        Background::Solid { color } => vec![
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("color=c={}:s={w}x{h}", normalize_color(color)),
        ],
        Background::Gradient { from, to } => vec![
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!(
                "gradients=s={w}x{h}:c0={}:c1={}:x0=0:y0=0:x1=0:y1={h}",
                normalize_color(from),
                normalize_color(to)
            ),
        ],
        Background::Image { path } => {
            vec!["-loop".into(), "1".into(), "-i".into(), path.display().to_string()]
        }
        Background::None => unreachable!("None handled before background_input"),
    }
}

/// ffmpeg color syntax accepts `0xRRGGBB` or names; map `#rrggbb` → `0xrrggbb`.
fn normalize_color(c: &str) -> String {
    if let Some(hex) = c.strip_prefix('#') {
        format!("0x{hex}")
    } else {
        c.to_string()
    }
}

/// Build the full ffmpeg argument list to render `project` to `output`.
pub fn build_command(project: &Project, output: &str) -> RenderCommand {
    let fps = project.output.fps;
    let graph = build_graph(project, fps);
    let (vcodec, extra): (&str, &[&str]) = match project.output.codec {
        Codec::H264 => ("libx264", &["-crf", "20", "-preset", "medium"]),
        Codec::Hevc => ("libx265", &["-crf", "24", "-preset", "medium"]),
    };

    // Captured audio tracks become extra inputs after the source and any
    // background inputs. Their input indices start right after those, so the
    // background labels (`[1:v]`, `[2:v]`) the graph already uses stay valid.
    let audio = &project.source.audio_paths;
    let audio_base = 1 + graph.extra_inputs.len();
    let mut filter_complex = graph.filter_complex;
    let audio_map: Option<String> = match audio.len() {
        0 => None,
        n => {
            // Every track — even a lone one — goes through the chain so the
            // output layout is normalized. A mono capture device reports its
            // layout as "1 channels (FL)", which ffmpeg's AAC encoder refuses
            // ("Unsupported channel layout"), failing the whole render with an
            // empty file. Mapping `N:a` straight to the encoder is what used to
            // trip that; `aformat` gives AAC something it will accept.
            let mut chain = String::from(";");
            for k in 0..n {
                chain += &format!("[{}:a]aresample=48000[aud{k}];", audio_base + k);
            }
            for k in 0..n {
                chain += &format!("[aud{k}]");
            }
            if n > 1 {
                chain += &format!("amix=inputs={n}:normalize=0,");
            }
            chain += "aformat=sample_fmts=fltp:channel_layouts=stereo[aout]";
            filter_complex.push_str(&chain);
            Some("[aout]".into())
        }
    };

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        project.source.video_path.display().to_string(),
    ];
    for group in graph.extra_inputs {
        args.extend(group);
    }
    for path in audio {
        args.push("-i".into());
        args.push(path.display().to_string());
    }
    args.extend([
        "-filter_complex".into(),
        filter_complex,
        "-map".into(),
        "[v]".into(),
    ]);
    if let Some(m) = &audio_map {
        args.push("-map".into());
        args.push(m.clone());
    }
    args.extend([
        "-r".into(),
        format!("{fps}"),
        "-c:v".into(),
        vcodec.into(),
    ]);
    args.extend(extra.iter().map(|s| s.to_string()));
    args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    if audio_map.is_some() {
        args.extend(["-c:a".into(), "aac".into()]);
        // NB: do *not* add `-shortest` here. Capture stops the screen grabber
        // before the audio streams, so tracks outlive the video by a few
        // hundred ms and clamping looks tempting — but the styled background is
        // an infinite `gradients` source, and `-shortest` resolves the end
        // condition against it, producing "at least one of its streams received
        // no packets" and no output file at all. The trailing audio is
        // cosmetic; a broken render is not.
    }
    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        output.to_string(),
    ]);

    RenderCommand { args }
}

/// Build an ffmpeg command that renders the project to an **image sequence**
/// (e.g. `dir/%05d.png`) at `fps`, instead of an encoded video. Used to produce
/// a fast, low-res preview the UI can play back frame-by-frame. Downscale by
/// lowering `project.output.height` on a clone before calling this.
pub fn build_frames_command(project: &Project, out_pattern: &str, fps: f64) -> RenderCommand {
    let graph = build_graph(project, fps);
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        project.source.video_path.display().to_string(),
    ];
    for group in graph.extra_inputs {
        args.extend(group);
    }
    args.extend([
        "-filter_complex".into(),
        graph.filter_complex,
        "-map".into(),
        "[v]".into(),
        "-r".into(),
        format!("{fps}"),
        out_pattern.to_string(),
    ]);
    RenderCommand { args }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aperture_core::{Background, Rect, SourceClip, Size, TimeRange};

    fn base() -> Project {
        let src = SourceClip {
            video_path: "raw.mp4".into(),
            events_path: None,
            audio_paths: Vec::new(),
            size: Size::new(1920, 1080),
            fps: 60.0,
            duration: 10.0,
        };
        Project::new("t", src)
    }

    #[test]
    fn redaction_comes_before_camera() {
        let mut p = base();
        p.redactions.push(Redaction {
            id: "r1".into(),
            region: Rect::new(100.0, 100.0, 200.0, 80.0),
            style: RedactionStyle::Blur,
            window: None,
        });
        let g = build_graph(&p, 30.0);
        let red_at = g.filter_complex.find("boxblur").unwrap();
        let cam_at = g.filter_complex.find("zoompan").unwrap();
        assert!(red_at < cam_at, "redaction must precede the zoom camera");
    }

    #[test]
    fn black_redaction_uses_drawbox_with_window() {
        let mut p = base();
        p.redactions.push(Redaction {
            id: "r1".into(),
            region: Rect::new(10.0, 20.0, 30.0, 40.0),
            style: RedactionStyle::Black,
            window: Some(TimeRange::new(1.0, 2.0)),
        });
        let g = build_graph(&p, 30.0);
        assert!(g.filter_complex.contains("drawbox"));
        assert!(g.filter_complex.contains("enable=between(t\\,1.000\\,2.000)"));
    }

    #[test]
    fn command_is_silent_without_captured_audio() {
        let p = base();
        let cmd = build_command(&p, "out.mp4");
        assert!(cmd.args.iter().any(|a| a == "[v]"));
        assert!(cmd.args.iter().any(|a| a == "libx264"));
        // gdigrab has no audio; with no captured tracks there's no audio map.
        assert!(!cmd.args.iter().any(|a| a == "-c:a"));
        assert!(!cmd.args.iter().any(|a| a == "0:a?"));
        assert_eq!(cmd.args.last().unwrap(), "out.mp4");
    }

    #[test]
    fn single_audio_track_is_mapped() {
        let mut p = base();
        p.style.background = Background::None; // no bg inputs → audio input index 1
        p.source.audio_paths = vec!["mic.wav".into()];
        let cmd = build_command(&p, "out.mp4");
        assert!(cmd.args.iter().any(|a| a == "mic.wav"));
        // The track is routed through the filter chain, not mapped as `1:a`
        // directly — see `every_audio_path_normalizes_channel_layout`.
        assert!(cmd.args.iter().any(|a| a.contains("[1:a]aresample=48000")));
        assert!(cmd.args.iter().any(|a| a == "[aout]"));
        assert!(cmd.args.iter().any(|a| a == "aac"));
    }

    /// Regression: a mono capture device reports its layout as "1 channels
    /// (FL)", which ffmpeg's AAC encoder rejects outright — the render then
    /// fails with "at least one of its streams received no packets" and writes
    /// a zero-byte file. Every audio path must end in an `aformat` that hands
    /// AAC a layout it accepts, whether there is one track or several.
    #[test]
    fn every_audio_path_normalizes_channel_layout() {
        for tracks in [
            vec!["mic.wav".into()],
            vec!["mic.wav".into(), "system.wav".into()],
        ] {
            let mut p = base();
            p.style.background = Background::None;
            let n = tracks.len();
            p.source.audio_paths = tracks;
            let cmd = build_command(&p, "out.mp4");
            assert!(
                cmd.args
                    .iter()
                    .any(|a| a.contains("aformat=sample_fmts=fltp:channel_layouts=stereo[aout]")),
                "{n} track(s): audio chain must normalize the channel layout"
            );
            // And every `-map` target must be a filter label: mapping a raw
            // input stream would bypass the normalizing chain entirely.
            let mapped: Vec<&String> = cmd
                .args
                .windows(2)
                .filter(|w| w[0] == "-map")
                .map(|w| &w[1])
                .collect();
            assert_eq!(mapped, vec!["[v]", "[aout]"], "{n} track(s): unexpected -map targets");
        }
    }

    #[test]
    fn multiple_audio_tracks_are_mixed() {
        let mut p = base();
        p.style.background = Background::None;
        p.source.audio_paths = vec!["mic.wav".into(), "system.wav".into()];
        let cmd = build_command(&p, "out.mp4");
        let inputs = cmd
            .args
            .iter()
            .filter(|a| a.as_str() == "mic.wav" || a.as_str() == "system.wav")
            .count();
        assert_eq!(inputs, 2);
        assert!(cmd.args.iter().any(|a| a.contains("amix=inputs=2")));
        assert!(cmd.args.iter().any(|a| a == "[aout]"));
        assert!(cmd.args.iter().any(|a| a == "aac"));
    }

    #[test]
    fn gradient_background_adds_lavfi_input() {
        let p = base(); // default style is a gradient
        let g = build_graph(&p, 30.0);
        assert!(g.extra_inputs.iter().flatten().any(|s| s.contains("gradients")));
    }
}
