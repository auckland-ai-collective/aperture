# Aperture

An **automation-first** screen recorder that produces automatically-polished
recordings — click-driven zooms, smooth camera moves, background/shadow styling,
redaction — with **no manual keyframing**. Cross-platform by design (Windows +
macOS share one engine); driveable from a terminal **and** from an AI agent over
MCP.

This repository is the first vertical slice of the spec in [`aperture.hd`](aperture.hd):
a real, working `record → auto-zoom → composite → export` pipeline, plus the
non-destructive project model and the automation surfaces (CLI + MCP) that the
rest of the product grows out of.

## Architecture

The spec's key decision — isolate everything OS-specific behind a thin
capture/encode layer, share the expensive parts — maps directly onto the crate
layout:

| Crate | Role | Platform? |
|-------|------|-----------|
| `aperture-core` | Non-destructive project model, geometry, input-event stream. Pure data + logic. | Shared |
| `aperture-autozoom` | Click/movement-driven auto-zoom engine (the differentiator). Pure. | Shared |
| `aperture-cursor` | Cursor smoothing (1€ filter) + resampling. Pure. | Shared |
| `aperture-capture` | Screen + input-event capture behind thin traits. | Windows + macOS |
| `aperture-render` | Offline compositor: project → ffmpeg filter graph → MP4. | Shared |
| `aperture-project` | Shared project-editing operations (used by both front-ends). | Shared |
| `aperture-cli` | `aperture` — the scriptable command-line front-end. | Shared |
| `aperture-mcp` | `aperture-mcp` — an MCP server exposing the same ops to agents. | Shared |
| `aperture-gui` | `aperture-gui` — native egui desktop app (record / edit / style / export). | Shared |

The heavy pieces are backend-agnostic today so the native GPU compositor (wgpu),
native capture (ScreenCaptureKit / Windows.Graphics.Capture), and whisper.cpp
captions slot in behind the existing surfaces without reworking the model.

### How the automation works

1. **Capture** — `ScreenCapture` records the raw desktop (via ffmpeg's platform
   grabber for P0) while `EventCapture` records a native, timestamped
   cursor/click/key stream. Both are stored alongside a non-destructive
   `.aperture` project; the raw video is never modified.
2. **Auto-zoom** — `aperture-autozoom` clusters click/dwell "attention points"
   in time and space and emits eased `ZoomSegment`s (a virtual camera path).
3. **Composite** — `aperture-render` turns the project into an ffmpeg filter
   graph: **redaction first** (in source coordinates, so it survives the camera
   moves — spec 13.5), then the time-varying zoom/pan `crop`, then background /
   padding / shadow / aspect framing.
4. **Export** — H.264/HEVC MP4, landscape/portrait/square.

Everything after capture is deterministic and unit-tested; the generated ffmpeg
graph has been validated to render (redaction, smoothstep-eased zoom, gradient
background, drop shadow, portrait reframe).

## Requirements

- **Rust** 1.85+.
- **ffmpeg / ffprobe** on `PATH` (used for capture and rendering in P0).

**On Windows**, the MSVC toolchain needs a working C linker + Windows SDK
(Visual Studio Build Tools → *Desktop development with C++*, including the
Windows 11 SDK). Without the SDK, `link.exe`/`kernel32.lib` are missing and
nothing — not even proc-macro build scripts — will link.

**On macOS**, grant **Screen Recording** to whichever app launches Aperture
(Terminal, your IDE, or the built binary) under *System Settings → Privacy &
Security → Screen Recording*. Without it ffmpeg's avfoundation grabber blocks
instead of failing, so a recording that hangs at startup is almost always a
missing grant. Input capture needs **no** Accessibility permission — see
`events_mac.rs` for why. `ffmpeg` from Homebrew (`brew install ffmpeg`) is
built with the GPL filters (`boxblur`, `gradients`) the renderer relies on.

## Build & test

```sh
cargo build
cargo test        # pure-logic crates are fully unit-tested
```

## Desktop app (the interface)

```sh
cargo run -p aperture-gui        # or run target\release\aperture-gui.exe
```

A native window opens on **Home**: set a name/fps, choose **what to capture** —
a specific **Monitor** (picked from live thumbnails of each display), an
application **Window** (picked from a list, with a preview of the selection), a
numeric **Region**, or **All monitors** — and hit **Start recording**. Move the
mouse and click around, then **Stop & edit** to jump to the editor, where you
can:

- watch the **auto-zoom** segments that were generated (blue framing on the
  preview), and regenerate them with a zoom slider,
- **drag on the preview** to add blur / pixelate / black **redactions** (they're
  authored in source pixels, so they survive the camera moves),
- restyle the **background / padding / shadow**, switch **16:9 / 9:16 / 1:1** and
  output height,
- flip to the **Preview** tab to **play a low-res proxy of the exact final
  render** (zoom, redaction, styling — everything) with play/pause and a
  scrubber, before committing to a full export, and
- **Export** to an MP4 (rendered on a background thread) and open it.

Everything the window does is the same engine the CLI and MCP server drive.

## CLI usage

```sh
# Record the full screen for 12s, then auto-generate zooms.
aperture record --duration 12 -o demo

# Or record until you press Enter:
aperture record -o demo

# Inspect the project.
aperture info demo

# Regenerate auto-zoom with a punchier zoom factor.
aperture autozoom demo --zoom 2.4

# Add a manual zoom and a redaction (redaction is in source pixels).
aperture zoom demo --at 3.0:6.0 --rect 800,400,640,360
aperture redact demo --rect 1600,40,300,60 --style blur

# Reframe vertical and restyle.
aperture aspect demo portrait
aperture background demo gradient:#1e1b4b,#4c1d95

# Render (or just print the ffmpeg command).
aperture export demo -o demo.mp4
aperture render-command demo -o demo.mp4
```

A project directory holds `raw.mp4`, `events.json`, and `project.aperture`
(the non-destructive edit).

## MCP server (agent control)

`aperture-mcp` speaks the MCP stdio transport (newline-delimited JSON-RPC 2.0)
and exposes the same operations as tools: `aperture_record`, `aperture_autozoom`,
`aperture_add_zoom`, `aperture_add_redaction`, `aperture_set_aspect`,
`aperture_set_background`, `aperture_export`, `aperture_render_command`,
`aperture_info`.

Example client registration:

```json
{
  "mcpServers": {
    "aperture": { "command": "aperture-mcp", "args": [] }
  }
}
```

## Scope of this slice

**Implemented (P0 core):** cross-platform project model; native cursor/click
capture (Windows + macOS); full-screen/region/window screen capture; auto-zoom engine;
manual zoom regions; redaction (blur/pixelate/black, survives pan/zoom);
background/padding/shadow styling; aspect switch (16:9 / 9:16 / 1:1);
non-destructive save/load; MP4 export up to 4K; **desktop app** + CLI + MCP.

**Known gaps / next up:** audio capture (mic + system audio) is not yet wired
into the ffmpeg graph; the wgpu GPU compositor, native WGC/ScreenCaptureKit
backends, whisper.cpp captions, cursor compositing (the smoother is built but not
yet drawn), and rounded corners are the planned follow-ups. Window capture is
picked from a list today; a live crosshair "hover a window to highlight it"
overlay is a planned enhancement. The in-app preview
plays a rendered low-res proxy (fast to build, a few seconds) rather than a
real-time GPU preview — that live compositor is a later milestone.

**macOS specifics.** Capture runs on avfoundation (screen device resolved at
runtime, never hardcoded — the index shifts as cameras come and go), with
display/window enumeration via CoreGraphics and input capture by polling
`CGEventSource` state. Region and window capture are a full-display grab plus a
`crop`, since avfoundation cannot target either directly; a window that moves
mid-recording therefore won't be followed. **System audio is not available**:
the loopback path is a WASAPI feature with no CoreAudio equivalent, so
`system_audio_available()` reports `false` and the UI disables the toggle rather
than silently recording nothing — capturing desktop sound needs a virtual output
device (BlackHole/Loopback) or a ScreenCaptureKit tap. Hardware encoding is
deliberately *not* used: `h264_videotoolbox` measured slower than `libx264` on
screen content and produced files ~11× larger at comparable settings.
