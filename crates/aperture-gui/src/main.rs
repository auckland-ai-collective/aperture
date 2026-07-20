//! Aperture desktop interface.
//!
//! A native egui/eframe window over the same engine the CLI and MCP server
//! drive: record the screen, watch auto-zoom get generated, draw redactions on
//! a preview, restyle, switch aspect, and export — no terminal required.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aperture_autozoom::AutoZoomConfig;
use aperture_capture::{
    AudioSettings, CaptureTarget, LevelMeter, MonitorInfo, RecordingSession, WindowInfo,
};
use aperture_core::{Aspect, Background, Project, Rect as SRect, RedactionStyle};
use aperture_project as ops;
use chrono::TimeZone;
use eframe::egui::{
    self, Align2, Color32, FontId, Pos2, Rect as ERect, Rounding, Sense, Shape, Stroke, UiBuilder,
    Vec2, ViewportCommand,
};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 720.0])
            .with_min_inner_size([740.0, 560.0])
            // Transparent so the recording controller's rounded corners read as
            // rounded (the borderless window itself is a rectangle). The editor
            // panels are opaque, so this is invisible outside the controller.
            .with_transparent(true)
            .with_title("Aperture"),
        ..Default::default()
    };
    eframe::run_native(
        "Aperture",
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(ApertureApp::default()))
        }),
    )
}

#[derive(PartialEq)]
enum Screen {
    Home,
    Editor,
}

/// Where the recording controller is in its lifecycle. Anything other than
/// `Idle` means capture is live and the window is morphed into the little bar.
#[derive(PartialEq, Clone, Copy)]
enum RecState {
    Idle,
    Recording,
    Paused,
}

/// A destructive controller action awaiting a second click. While one is armed,
/// a confirm chip flies out to the right of the bar.
#[derive(PartialEq, Clone, Copy)]
enum Confirm {
    Restart,
    Trash,
}

#[derive(PartialEq, Clone, Copy)]
enum CenterTab {
    Edit,
    Preview,
}

/// What the next recording will capture.
#[derive(PartialEq, Clone, Copy)]
enum SourceMode {
    Monitor,
    Window,
    Region,
    Desktop,
}

/// A rendered low-res preview: a folder of numbered PNG frames, plus an
/// optional mixed audio track played back in sync.
#[derive(Clone)]
struct PreviewClip {
    dir: PathBuf,
    frame_count: usize,
    fps: f64,
    audio: Option<PathBuf>,
}

struct ApertureApp {
    screen: Screen,
    status: String,

    // Home / recording
    project_name: String,
    fps: f64,
    session: Option<RecordingSession>,
    record_started: Option<Instant>,

    // Recording controller (Loom-style bar)
    rec_state: RecState,
    /// Completed `(pause, resume)` spans, in raw seconds from record start.
    pauses: Vec<(f64, f64)>,
    /// Start of an in-progress pause, if currently paused.
    pause_open: Option<f64>,
    /// A destructive action (Restart/Trash) armed and awaiting a second click.
    confirm: Option<Confirm>,
    /// Tracks whether the window is currently morphed into the controller, so
    /// the enter/exit transitions each fire exactly once.
    window_is_controller: bool,
    /// One-shot: whether we've asked DWM for a dark title bar yet.
    titlebar_dark: bool,
    /// Current controller window width; widened while a confirm chip is shown.
    ctrl_width: f32,
    /// Sticky controller position (outer top-left, in points): where the user
    /// last dragged the bar. Reused for every future recording and persisted
    /// across launches. `None` until the first recording picks a default.
    ctrl_pos: Option<Pos2>,
    /// Whether the controller window has reached its target position after the
    /// morph, so we only treat *later* moves as deliberate user drags.
    ctrl_settled: bool,
    /// The editor window's rect (outer top-left + inner size) captured at record
    /// start, restored when recording completes.
    editor_rect: Option<(Pos2, Vec2)>,

    // Source picker
    source_mode: SourceMode,
    monitors: Vec<MonitorInfo>,
    windows_list: Vec<WindowInfo>,
    selected_monitor: usize,
    selected_window: Option<usize>,
    region: [i64; 4],
    monitor_thumbs: Vec<Option<egui::TextureHandle>>,
    window_thumbs: std::collections::HashMap<usize, egui::TextureHandle>,
    requested_window_thumbs: std::collections::HashSet<usize>,
    thumbs_dir: PathBuf,
    sources_loaded: bool,

    // Audio (pre-recording)
    audio_inputs: Vec<String>,
    selected_mic: Option<usize>,
    capture_system_audio: bool,
    meter: Option<LevelMeter>,
    meter_level: f32,

    // Editor
    project: Option<Project>,
    project_dir: PathBuf,
    poster: Option<egui::TextureHandle>,
    source_size: (f64, f64),
    autozoom_factor: f32,
    redaction_style: RedactionStyle,
    draw_start: Option<Pos2>,

    // Style UI mirror
    bg_mode: u8, // 0 none, 1 solid, 2 gradient
    solid: [u8; 3],
    grad_from: [u8; 3],
    grad_to: [u8; 3],
    out_height: u32,

    // Export
    export_rx: Option<Receiver<Result<PathBuf, String>>>,
    exporting: bool,
    last_export: Option<PathBuf>,

    // Preview player
    center_tab: CenterTab,
    preview: Option<PreviewClip>,
    building_preview: bool,
    preview_rx: Option<Receiver<Result<PreviewClip, String>>>,
    playing: bool,
    play_pos: f64,
    last_tick: Option<Instant>,
    cur_frame: Option<(usize, egui::TextureHandle)>,

    // Preview audio playback (rodio). Kept alive on the UI thread.
    audio_out: Option<(rodio::OutputStream, rodio::OutputStreamHandle)>,
    audio_sink: Option<rodio::Sink>,
    preview_audio: Option<PathBuf>,
}

impl Default for ApertureApp {
    fn default() -> Self {
        Self {
            screen: Screen::Home,
            status: "Ready.".into(),
            project_name: "recording".into(),
            fps: 60.0,
            session: None,
            record_started: None,
            rec_state: RecState::Idle,
            pauses: Vec::new(),
            pause_open: None,
            confirm: None,
            window_is_controller: false,
            titlebar_dark: false,
            ctrl_width: CTRL_PILL_W,
            ctrl_pos: load_ctrl_pos(),
            ctrl_settled: false,
            editor_rect: None,
            source_mode: SourceMode::Monitor,
            monitors: Vec::new(),
            windows_list: Vec::new(),
            selected_monitor: 0,
            selected_window: None,
            region: [0, 0, 1280, 720],
            monitor_thumbs: Vec::new(),
            window_thumbs: std::collections::HashMap::new(),
            requested_window_thumbs: std::collections::HashSet::new(),
            thumbs_dir: recordings_root().join(".thumbs"),
            sources_loaded: false,
            audio_inputs: Vec::new(),
            selected_mic: None,
            capture_system_audio: false,
            meter: None,
            meter_level: 0.0,
            project: None,
            project_dir: PathBuf::new(),
            poster: None,
            source_size: (1920.0, 1080.0),
            autozoom_factor: 2.0,
            redaction_style: RedactionStyle::Blur,
            draw_start: None,
            bg_mode: 2,
            solid: [16, 16, 20],
            grad_from: [30, 27, 75],
            grad_to: [76, 29, 149],
            out_height: 1080,
            export_rx: None,
            exporting: false,
            last_export: None,
            center_tab: CenterTab::Edit,
            preview: None,
            building_preview: false,
            preview_rx: None,
            playing: false,
            play_pos: 0.0,
            last_tick: None,
            cur_frame: None,
            audio_out: None,
            audio_sink: None,
            preview_audio: None,
        }
    }
}

impl eframe::App for ApertureApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Re-assert our theme every frame so eframe's system-theme following can
        // never repaint the window in light mode.
        apply_theme(ctx);
        if !self.titlebar_dark {
            set_dark_titlebar(frame);
            self.titlebar_dark = true;
        }
        self.poll_export();
        self.poll_preview();

        // Morph the window into the controller bar (and back) exactly once per
        // transition, so a live recording never sits in-shot.
        let want_controller = self.rec_state != RecState::Idle;
        if want_controller && !self.window_is_controller {
            self.enter_controller_window(ctx, frame);
            self.window_is_controller = true;
        } else if !want_controller && self.window_is_controller {
            self.exit_controller_window(ctx, frame);
            self.window_is_controller = false;
        }
        if self.window_is_controller {
            // Grow the (transparent) window to host the confirm chip only while
            // one is armed, so we never leave an invisible click-blocker.
            let want_w = if self.confirm.is_some() {
                CTRL_PILL_W + CTRL_CHIP_W + CTRL_CHIP_GAP + 4.0
            } else {
                CTRL_PILL_W
            };
            if (self.ctrl_width - want_w).abs() > 0.5 {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(want_w, CTRL_PILL_H)));
                self.ctrl_width = want_w;
            }
            // Track the bar's position: once it has settled at the target, treat
            // any further move as a user drag and remember it (persisted on stop).
            if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
                let pos = outer.min;
                let target = self.ctrl_pos.unwrap_or(pos);
                if !self.ctrl_settled {
                    if (pos - target).length() <= 4.0 {
                        self.ctrl_settled = true;
                    }
                } else if self.ctrl_pos.map_or(true, |p| (p - pos).length() > 0.5) {
                    self.ctrl_pos = Some(pos);
                }
            }
            // Transparent panel so the rounded bar (painted in controller_ui)
            // shows against the transparent window corners.
            egui::CentralPanel::default()
                .frame(egui::Frame::none())
                .show(ctx, |ui| self.controller_ui(ui, ctx));
            ctx.request_repaint(); // keep the elapsed timer ticking
            return;
        }

        if self.exporting
            || self.building_preview
            || self.playing
            || self.session.is_some()
            || self.meter.is_some()
        {
            ctx.request_repaint();
        }

        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::none()
                    .fill(HEADER)
                    .inner_margin(egui::Margin::symmetric(18.0, 12.0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("●").color(RECORD_RED).size(11.0));
                    ui.add_space(3.0);
                    ui.label(egui::RichText::new("Aperture").size(19.0).strong().color(TEXT));
                    ui.add_space(9.0);
                    ui.label(
                        egui::RichText::new("automation-first screen recorder")
                            .color(TEXT_WEAK)
                            .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.screen == Screen::Editor
                            && ui.button("← New / Home").clicked()
                            && self.session.is_none()
                        {
                            self.screen = Screen::Home;
                        }
                    });
                });
            });

        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::none()
                    .fill(HEADER)
                    .inner_margin(egui::Margin::symmetric(18.0, 8.0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if self.exporting {
                        ui.spinner();
                    }
                    ui.label(egui::RichText::new(&self.status).color(TEXT_WEAK).size(12.0));
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| match self.screen {
            Screen::Home => self.home_ui(ui, ctx),
            Screen::Editor => self.editor_ui(ui, ctx),
        });
    }

    /// Clear to fully transparent while morphed into the controller so the pill's
    /// rounded corners actually read as rounded; opaque otherwise. (eframe's
    /// default clear is semi-transparent dark, which renders the corners as dark
    /// squares.)
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.window_is_controller {
            Color32::TRANSPARENT.to_normalized_gamma_f32()
        } else {
            BG.to_normalized_gamma_f32()
        }
    }
}

impl ApertureApp {
    // ---- Home / recording ------------------------------------------------

    fn home_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.ensure_sources();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(16.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(820.0);
                ui.scope(|ui| {
                    ui.set_width(820.0);

                    ui.label(egui::RichText::new("New recording").size(24.0).strong());
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new("Pick what to capture, then start.")
                            .color(TEXT_WEAK),
                    );
                    ui.add_space(16.0);

                    // Project + frame rate.
                    card(ui, |ui| {
                        egui::Grid::new("rec")
                            .num_columns(2)
                            .min_col_width(120.0)
                            .spacing([14.0, 12.0])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("Project name").color(TEXT_WEAK));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.project_name)
                                        .desired_width(360.0),
                                );
                                ui.end_row();

                                ui.label(egui::RichText::new("Frame rate").color(TEXT_WEAK));
                                ui.add(
                                    egui::DragValue::new(&mut self.fps)
                                        .range(15.0..=120.0)
                                        .suffix(" fps"),
                                );
                                ui.end_row();
                            });
                    });

                    ui.add_space(12.0);
                    self.source_picker_ui(ui, ctx);

                    ui.add_space(12.0);
                    self.audio_picker_ui(ui);

                    ui.add_space(20.0);
                    let ready = self.source_ready();
                    ui.vertical_centered(|ui| {
                        if ui
                            .add_enabled(
                                ready,
                                cta_button(
                                    "●  Start recording",
                                    RECORD_RED,
                                    Vec2::new(260.0, 46.0),
                                ),
                            )
                            .clicked()
                        {
                            self.start_recording(ctx);
                        }
                        ui.add_space(10.0);
                        if ui
                            .add(egui::Button::new("Open existing project…").frame(false))
                            .clicked()
                        {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.open_project(&dir);
                            }
                        }
                    });
                    ui.add_space(24.0);
                });
            });
        });
    }

    fn start_recording(&mut self, ctx: &egui::Context) {
        let dir = new_project_dir(&self.project_name);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status = format!("Could not create project folder: {e}");
            return;
        }
        // Release the mic from the test meter before the recorder claims it.
        self.stop_meter();
        let target = self.capture_target();
        let audio = self.audio_settings();
        match RecordingSession::start(
            target,
            dir.join("raw.mp4"),
            dir.join("events.json"),
            self.fps,
            audio,
        ) {
            Ok(session) => {
                self.project_dir = dir;
                self.session = Some(session);
                self.record_started = Some(Instant::now());
                self.pauses.clear();
                self.pause_open = None;
                self.rec_state = RecState::Recording;
                self.status = "Recording…".into();
                ctx.request_repaint();
            }
            Err(e) => {
                self.rec_state = RecState::Idle;
                self.status = format!("Failed to start recording: {e:#}");
            }
        }
    }

    // ---- recording controller -------------------------------------------

    /// Raw seconds since capture started (includes paused time).
    fn raw_elapsed(&self) -> f64 {
        self.record_started
            .map(|i| i.elapsed().as_secs_f64())
            .unwrap_or(0.0)
    }

    /// Elapsed time with paused spans removed — what the controller shows.
    fn effective_elapsed(&self) -> f64 {
        let raw = self.raw_elapsed();
        let mut paused: f64 = self.pauses.iter().map(|(s, e)| e - s).sum();
        if let Some(s) = self.pause_open {
            paused += (raw - s).max(0.0);
        }
        (raw - paused).max(0.0)
    }

    /// Toggle pause/resume. Capture keeps running; we only record the span so
    /// it can be cut out at Stop (see `aperture_capture::splice_out_pauses`).
    fn toggle_pause(&mut self) {
        self.confirm = None;
        match self.rec_state {
            RecState::Recording => {
                self.pause_open = Some(self.raw_elapsed());
                self.rec_state = RecState::Paused;
                self.status = "Paused.".into();
            }
            RecState::Paused => {
                if let Some(s) = self.pause_open.take() {
                    self.pauses.push((s, self.raw_elapsed()));
                }
                self.rec_state = RecState::Recording;
                self.status = "Recording…".into();
            }
            RecState::Idle => {}
        }
    }

    /// Throw away the current session + its files without keeping anything.
    fn discard_session(&mut self) {
        self.confirm = None;
        if let Some(session) = self.session.take() {
            let _ = session.stop(); // finalize then throw away
        }
        let old_dir = std::mem::take(&mut self.project_dir);
        if old_dir.exists() {
            let _ = std::fs::remove_dir_all(&old_dir);
        }
        self.record_started = None;
        self.pauses.clear();
        self.pause_open = None;
    }

    /// Restart (↻): discard everything captured so far and immediately start a
    /// brand-new recording, staying in the controller.
    fn restart_recording(&mut self, ctx: &egui::Context) {
        self.discard_session();
        // Re-arm; start_recording flips rec_state back to Recording on success.
        self.start_recording(ctx);
    }

    /// Trash (🗑): cancel — discard everything and leave the controller for Home.
    fn cancel_recording(&mut self) {
        self.discard_session();
        self.rec_state = RecState::Idle; // restores the window; screen stays Home
        self.status = "Recording discarded.".into();
    }

    /// Morph the main window into a small always-on-top vertical bar docked at
    /// the left of the active monitor, and hide it from screen capture.
    fn enter_controller_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        // Remember where (and how big) the editor window is, to restore on stop.
        let (outer, inner) =
            ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));
        if let (Some(o), Some(inr)) = (outer, inner) {
            self.editor_rect = Some((o.min, inr.size()));
        }
        // Dock at the sticky position if the user has one, else the default
        // left-centre of the active monitor (which then becomes sticky).
        let target = self.ctrl_pos.unwrap_or_else(|| {
            let (x, y) = self.controller_origin(CTRL_PILL_H);
            Pos2::new(x, y)
        });
        self.ctrl_pos = Some(target);
        self.ctrl_settled = false;
        self.confirm = None;
        self.ctrl_width = CTRL_PILL_W;
        ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(CTRL_PILL_W, CTRL_PILL_H)));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target));
        set_capture_excluded(frame, true);
    }

    /// Restore the full editor window (position + size) after recording ends,
    /// and persist the controller's position for next time.
    fn exit_controller_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        set_capture_excluded(frame, false);
        if let Some(p) = self.ctrl_pos {
            save_ctrl_pos(p);
        }
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
        ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
        match self.editor_rect.take() {
            Some((pos, size)) => {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
            }
            None => ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(920.0, 720.0))),
        }
    }

    /// Top-left corner for the controller bar: left edge of the active monitor,
    /// vertically centered. Falls back to a sane default with no monitor info.
    fn controller_origin(&self, h: f32) -> (f32, f32) {
        let m = self
            .monitors
            .get(self.selected_monitor)
            .or_else(|| self.monitors.iter().find(|m| m.primary))
            .or_else(|| self.monitors.first());
        match m {
            Some(m) => {
                let x = m.bounds.x as f32 + 24.0;
                let y = m.bounds.y as f32 + ((m.bounds.height as f32 - h) * 0.5).max(0.0);
                (x, y)
            }
            None => (24.0, 200.0),
        }
    }

    /// The Loom-style vertical controller shown while recording. Everything is
    /// vector-drawn so it matches the reference exactly regardless of fonts.
    fn controller_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Charcoal pill anchored to the left; the window may be wider to host a
        // confirm chip, and the extra area stays transparent.
        let full = ui.max_rect();
        let pill = ERect::from_min_size(full.min, Vec2::new(CTRL_PILL_W, full.height()));
        ui.painter()
            .rect_filled(pill, Rounding::same(17.0), Color32::from_rgb(38, 38, 42));

        let paused = self.rec_state == RecState::Paused;
        // Screen-rect of whichever destructive icon is currently armed, so the
        // confirm chip can line up with it.
        let mut armed_rect: Option<ERect> = None;

        ui.allocate_new_ui(UiBuilder::new().max_rect(pill), |ui| {
            egui::Frame::none()
                .inner_margin(egui::Margin::symmetric(8.0, 8.0))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.vertical_centered(|ui| {
                        // Drag handle: three dots. Press-drag moves the window.
                        let (hrect, hresp) = ui
                            .allocate_exact_size(Vec2::new(34.0, 12.0), Sense::click_and_drag());
                        if hresp.drag_started_by(egui::PointerButton::Primary) {
                            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                        }
                        let dot = if hresp.hovered() {
                            Color32::from_rgb(150, 150, 158)
                        } else {
                            Color32::from_rgb(105, 105, 114)
                        };
                        let cy = hrect.center().y;
                        for dx in [-6.0, 0.0, 6.0] {
                            ui.painter()
                                .circle_filled(Pos2::new(hrect.center().x + dx, cy), 1.6, dot);
                        }
                        ui.add_space(6.0);

                        // Timer, e.g. "0:10".
                        let t = self.effective_elapsed() as u64;
                        ui.label(
                            egui::RichText::new(format!("{}:{:02}", t / 60, t % 60))
                                .color(Color32::from_rgb(240, 240, 243))
                                .size(14.0)
                                .strong(),
                        );
                        ui.add_space(10.0);

                        // Stop — the prominent red button.
                        if big_button(ui, Color32::from_rgb(228, 68, 41), Icon::Stop)
                            .on_hover_text("Stop & edit")
                            .clicked()
                        {
                            self.stop_recording(ctx);
                        }
                        ui.add_space(8.0);

                        // Pause / Resume — slate button.
                        let (icon, tip) = if paused {
                            (Icon::Play, "Resume")
                        } else {
                            (Icon::Pause, "Pause")
                        };
                        if big_button(ui, Color32::from_rgb(90, 106, 112), icon)
                            .on_hover_text(tip)
                            .clicked()
                        {
                            self.toggle_pause();
                        }
                        ui.add_space(11.0);

                        // Restart — arms a confirm chip (second click commits).
                        let reload = icon_button(ui, Icon::Reload)
                            .on_hover_text("Restart — discard & re-record");
                        if reload.clicked() {
                            self.confirm = toggle_confirm(self.confirm, Confirm::Restart);
                        }
                        if self.confirm == Some(Confirm::Restart) {
                            armed_rect = Some(reload.rect);
                        }
                        ui.add_space(10.0);

                        // Divider.
                        let (drect, _) =
                            ui.allocate_exact_size(Vec2::new(31.0, 1.0), Sense::hover());
                        let y = drect.center().y;
                        ui.painter().line_segment(
                            [Pos2::new(drect.left(), y), Pos2::new(drect.right(), y)],
                            Stroke::new(1.0, Color32::from_rgb(72, 72, 80)),
                        );
                        ui.add_space(10.0);

                        // Trash — arms a confirm chip (second click commits).
                        let trash =
                            icon_button(ui, Icon::Trash).on_hover_text("Cancel & delete");
                        if trash.clicked() {
                            self.confirm = toggle_confirm(self.confirm, Confirm::Trash);
                        }
                        if self.confirm == Some(Confirm::Trash) {
                            armed_rect = Some(trash.rect);
                        }
                    });
                });
        });

        // Confirm chip: flies out to the right of the armed icon.
        if let (Some(kind), Some(arect)) = (self.confirm, armed_rect) {
            let chip = ERect::from_min_size(
                Pos2::new(pill.right() + CTRL_CHIP_GAP, arect.center().y - 12.0),
                Vec2::new(CTRL_CHIP_W, 24.0),
            );
            let resp = ui.interact(chip, egui::Id::new("ctrl-confirm"), Sense::click());
            let (base, label) = match kind {
                Confirm::Restart => (Color32::from_rgb(64, 64, 72), "Confirm"),
                Confirm::Trash => (Color32::from_rgb(150, 44, 40), "Confirm"),
            };
            let fill = if resp.hovered() { lighten(base, 20) } else { base };
            ui.painter().rect_filled(chip, Rounding::same(7.0), fill);
            ui.painter().text(
                chip.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(10.0),
                Color32::from_rgb(245, 245, 247),
            );
            if resp.clicked() {
                match kind {
                    Confirm::Restart => self.restart_recording(ctx),
                    Confirm::Trash => self.cancel_recording(),
                }
            }
        }
    }

    // ---- source picker ---------------------------------------------------

    fn ensure_sources(&mut self) {
        if !self.sources_loaded {
            self.refresh_sources();
        }
    }

    fn refresh_sources(&mut self) {
        self.monitors = aperture_capture::list_monitors();
        self.windows_list = aperture_capture::list_windows();
        self.refresh_audio_devices();
        self.monitor_thumbs = vec![None; self.monitors.len()];
        self.window_thumbs.clear();
        self.requested_window_thumbs.clear();
        self.selected_monitor = self
            .monitors
            .iter()
            .position(|m| m.primary)
            .unwrap_or(0);
        self.selected_window = None;
        let _ = std::fs::create_dir_all(&self.thumbs_dir);

        // Grab monitor thumbnails off-thread; the UI loads them as files appear.
        let dir = self.thumbs_dir.clone();
        let mons = self.monitors.clone();
        std::thread::spawn(move || {
            for m in mons {
                let _ = aperture_capture::grab_thumbnail(
                    &CaptureTarget::Region(m.bounds),
                    dir.join(format!("monitor-{}.png", m.index)),
                );
            }
        });
        self.sources_loaded = true;
    }

    /// Enumerate microphones and preselect the system default input.
    fn refresh_audio_devices(&mut self) {
        // Stop any live meter — the device it holds may be about to disappear.
        self.stop_meter();
        self.audio_inputs = aperture_capture::list_input_devices();
        let default = aperture_capture::default_input_device();
        self.selected_mic = default
            .as_deref()
            .and_then(|d| self.audio_inputs.iter().position(|n| n == d))
            .or(if self.audio_inputs.is_empty() { None } else { Some(0) });
    }

    fn selected_mic_name(&self) -> Option<String> {
        self.selected_mic
            .and_then(|i| self.audio_inputs.get(i))
            .cloned()
    }

    /// The audio the next recording will capture, from the current UI state.
    fn audio_settings(&self) -> AudioSettings {
        AudioSettings {
            mic: self.selected_mic_name(),
            system_audio: self.capture_system_audio,
        }
    }

    fn start_meter(&mut self) {
        self.meter = Some(LevelMeter::start(self.selected_mic_name()));
        self.meter_level = 0.0;
    }

    fn stop_meter(&mut self) {
        self.meter = None;
        self.meter_level = 0.0;
    }

    /// Mic picker + system-audio toggle + a live "test the signal" level meter.
    fn audio_picker_ui(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Audio").size(13.0).strong().color(TEXT));
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("mic and/or system sound")
                        .color(TEXT_WEAK)
                        .size(12.0),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("↻").on_hover_text("Re-scan audio devices").clicked() {
                        self.refresh_audio_devices();
                    }
                });
            });
            ui.add_space(10.0);
            egui::Grid::new("audio").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Microphone");
                if self.audio_inputs.is_empty() {
                    ui.label(egui::RichText::new("No input devices found. Click ↻.").weak());
                } else {
                    let mut changed = false;
                    let selected_text = match self.selected_mic {
                        Some(i) => truncate(&self.audio_inputs[i], 42),
                        None => "None (no mic)".to_string(),
                    };
                    egui::ComboBox::from_id_salt("mic-combo")
                        .selected_text(selected_text)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            changed |= ui
                                .selectable_value(&mut self.selected_mic, None, "None (no mic)")
                                .changed();
                            for i in 0..self.audio_inputs.len() {
                                let name = truncate(&self.audio_inputs[i], 46);
                                changed |= ui
                                    .selectable_value(&mut self.selected_mic, Some(i), name)
                                    .changed();
                            }
                        });
                    // Retarget a running meter when the device changes.
                    if changed && self.meter.is_some() {
                        self.start_meter();
                    }
                }
                ui.end_row();

                ui.label("Test input");
                ui.horizontal(|ui| {
                    let testing = self.meter.is_some();
                    let label = if testing { "■ Stop test" } else { "▶ Test mic" };
                    let can_test = self.selected_mic.is_some();
                    if ui.add_enabled(can_test, egui::Button::new(label)).clicked() {
                        if testing {
                            self.stop_meter();
                        } else {
                            self.start_meter();
                        }
                    }
                    self.level_meter_ui(ui);
                });
                ui.end_row();

                ui.label("System audio");
                ui.checkbox(&mut self.capture_system_audio, "Capture desktop sound (loopback)");
                ui.end_row();
            });
            if self.capture_system_audio && !aperture_capture::system_audio_available() {
                ui.label(
                    egui::RichText::new(
                        "No output device found for loopback — system audio may be silent.",
                    )
                    .color(Color32::from_rgb(220, 160, 60)),
                );
            }
        });
    }

    /// Draw the live input-level bar; reads and decays the meter each frame.
    fn level_meter_ui(&mut self, ui: &mut egui::Ui) {
        // Peak-hold with decay: jump to the latest peak, fall back slowly.
        if let Some(m) = &self.meter {
            let peak = m.level();
            self.meter_level = (self.meter_level * 0.85).max(peak);
        }
        let level = self.meter_level.clamp(0.0, 1.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(180.0, 16.0), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, Color32::from_gray(30));
        if self.meter.is_some() {
            let mut fill = rect;
            fill.set_width(rect.width() * level);
            // Green → yellow → red as the signal approaches clipping.
            let col = if level > 0.85 {
                Color32::from_rgb(230, 70, 70)
            } else if level > 0.6 {
                Color32::from_rgb(230, 200, 60)
            } else {
                Color32::from_rgb(70, 200, 110)
            };
            painter.rect_filled(fill, 3.0, col);
        } else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "idle",
                egui::FontId::proportional(11.0),
                Color32::GRAY,
            );
        }
    }

    fn source_ready(&self) -> bool {
        match self.source_mode {
            SourceMode::Monitor => !self.monitors.is_empty(),
            SourceMode::Window => self.selected_window.is_some(),
            SourceMode::Region => self.region[2] > 0 && self.region[3] > 0,
            SourceMode::Desktop => true,
        }
    }

    fn capture_target(&self) -> CaptureTarget {
        match self.source_mode {
            SourceMode::Monitor => self
                .monitors
                .get(self.selected_monitor)
                .map(|m| CaptureTarget::Region(m.bounds))
                .unwrap_or(CaptureTarget::FullScreen),
            SourceMode::Window => match self.selected_window.and_then(|i| self.windows_list.get(i)) {
                Some(w) => CaptureTarget::Window(w.title.clone()),
                None => CaptureTarget::FullScreen,
            },
            SourceMode::Region => CaptureTarget::Region(SRect::new(
                self.region[0] as f64,
                self.region[1] as f64,
                self.region[2] as f64,
                self.region[3] as f64,
            )),
            SourceMode::Desktop => CaptureTarget::FullScreen,
        }
    }

    fn source_picker_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Capture").size(13.0).strong().color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("↻").on_hover_text("Re-scan monitors & windows").clicked() {
                        self.refresh_sources();
                    }
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.source_mode, SourceMode::Monitor, "Monitor");
                ui.selectable_value(&mut self.source_mode, SourceMode::Window, "Window");
                ui.selectable_value(&mut self.source_mode, SourceMode::Region, "Region");
                ui.selectable_value(&mut self.source_mode, SourceMode::Desktop, "All monitors");
            });
            ui.add_space(10.0);
            ui.scope(|ui| {
                ui.set_min_height(180.0);
                match self.source_mode {
                SourceMode::Monitor => self.monitor_picker_ui(ui, ctx),
                SourceMode::Window => self.window_picker_ui(ui, ctx),
                SourceMode::Region => {
                    ui.horizontal(|ui| {
                        ui.label("x, y, w, h");
                        for v in &mut self.region {
                            ui.add(egui::DragValue::new(v).range(-20000..=20000));
                        }
                    });
                    ui.label(
                        egui::RichText::new("Region is in virtual-desktop pixels.").weak(),
                    );
                }
                SourceMode::Desktop => {
                    let (w, h) = self.desktop_extent();
                    ui.label(format!(
                        "Captures the entire virtual desktop — all monitors ({w}×{h} px)."
                    ));
                }
            }
            });
        });
    }

    fn monitor_picker_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.monitors.is_empty() {
            ui.label("No monitors detected. Click ↻ to re-scan.");
            return;
        }
        // Lazy-load thumbnails as their files appear.
        let mut pending = false;
        for i in 0..self.monitors.len() {
            if self.monitor_thumbs[i].is_none() {
                let path = self
                    .thumbs_dir
                    .join(format!("monitor-{}.png", self.monitors[i].index));
                match (path.exists(), load_png(ctx, &path)) {
                    (true, Some(t)) => self.monitor_thumbs[i] = Some(t),
                    _ => pending = true,
                }
            }
        }

        let mut pick = None;
        ui.horizontal_wrapped(|ui| {
            for i in 0..self.monitors.len() {
                let selected = self.selected_monitor == i;
                let m = &self.monitors[i];
                let (mw, mh) = (m.bounds.width as f32, m.bounds.height as f32);
                let name = m.name.clone();
                // Two monitors can show near-identical content (e.g. the same
                // idle screensaver), so always show what actually distinguishes
                // them: resolution and virtual-desktop position.
                let spec = format!(
                    "{}×{} · @{},{}",
                    m.bounds.width as i64,
                    m.bounds.height as i64,
                    m.bounds.x as i64,
                    m.bounds.y as i64,
                );
                ui.allocate_ui(Vec2::new(200.0, 160.0), |ui| {
                    ui.vertical_centered(|ui| {
                        let w = 180.0;
                        let h = (w * mh / mw.max(1.0)).clamp(60.0, 130.0);
                        if let Some(Some(tex)) = self.monitor_thumbs.get(i) {
                            let resp =
                                ui.add(egui::ImageButton::new(egui::Image::new((tex.id(), Vec2::new(w, h)))));
                            if selected {
                                ui.painter().rect_stroke(
                                    resp.rect,
                                    4.0,
                                    Stroke::new(3.0, ACCENT),
                                );
                            }
                            if resp.clicked() {
                                pick = Some(i);
                            }
                        } else if ui
                            .add_sized([w, h], egui::Button::new("capturing preview…"))
                            .clicked()
                        {
                            pick = Some(i);
                        }
                        if ui.selectable_label(selected, name).clicked() {
                            pick = Some(i);
                        }
                        ui.label(egui::RichText::new(spec).weak().small());
                    });
                });
            }
        });
        if let Some(i) = pick {
            self.selected_monitor = i;
        }
        if pending {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn window_picker_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.windows_list.is_empty() {
            ui.label("No windows found. Click ↻ to re-scan.");
            return;
        }
        let mut clicked = None;
        egui::ScrollArea::vertical()
            .max_height(200.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (i, w) in self.windows_list.iter().enumerate() {
                    let sel = self.selected_window == Some(i);
                    if ui.selectable_label(sel, truncate(&w.title, 70)).clicked() {
                        clicked = Some(i);
                    }
                }
            });
        if let Some(i) = clicked {
            self.selected_window = Some(i);
        }

        ui.separator();
        if let Some(i) = self.selected_window {
            // Request this window's thumbnail once.
            if !self.window_thumbs.contains_key(&i) && !self.requested_window_thumbs.contains(&i) {
                self.requested_window_thumbs.insert(i);
                let _ = std::fs::create_dir_all(&self.thumbs_dir);
                let title = self.windows_list[i].title.clone();
                let path = self.thumbs_dir.join(format!("window-{i}.png"));
                std::thread::spawn(move || {
                    let _ = aperture_capture::grab_thumbnail(&CaptureTarget::Window(title), path);
                });
            }
            if !self.window_thumbs.contains_key(&i) {
                let path = self.thumbs_dir.join(format!("window-{i}.png"));
                if path.exists() {
                    if let Some(t) = load_png(ctx, &path) {
                        self.window_thumbs.insert(i, t);
                    }
                }
            }
            if let Some(t) = self.window_thumbs.get(&i) {
                let ts = t.size_vec2();
                let w = 360.0_f32.min(ts.x);
                let h = w * ts.y / ts.x.max(1.0);
                ui.add(egui::Image::new((t.id(), Vec2::new(w, h))));
            } else {
                ui.label("Capturing preview…");
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        } else {
            ui.label("Select a window from the list above.");
        }
    }

    fn desktop_extent(&self) -> (i64, i64) {
        if self.monitors.is_empty() {
            return (0, 0);
        }
        let (mut minx, mut miny, mut maxx, mut maxy) =
            (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for m in &self.monitors {
            minx = minx.min(m.bounds.x);
            miny = miny.min(m.bounds.y);
            maxx = maxx.max(m.bounds.x + m.bounds.width);
            maxy = maxy.max(m.bounds.y + m.bounds.height);
        }
        ((maxx - minx) as i64, (maxy - miny) as i64)
    }

    fn stop_recording(&mut self, ctx: &egui::Context) {
        let Some(session) = self.session.take() else {
            return;
        };
        // Close an open pause span at stop time; leave the controller.
        if let Some(s) = self.pause_open.take() {
            self.pauses.push((s, self.raw_elapsed()));
        }
        self.record_started = None;
        self.confirm = None;
        self.rec_state = RecState::Idle;
        self.status = "Finishing capture…".into();

        let (mut source, _stream) = match session.stop() {
            Ok(v) => v,
            Err(e) => {
                self.status = format!("Recording failed: {e:#}");
                return;
            }
        };

        // Cut every paused span out of the video, audio, and event stream so the
        // final recording has no gap. `source.*_path`s are still absolute here.
        if !self.pauses.is_empty() {
            let video = self.project_dir.join("raw.mp4");
            let events = self.project_dir.join("events.json");
            let audio = source.audio_paths.clone();
            match aperture_capture::splice_out_pauses(
                &video,
                &audio,
                Some(&events),
                &self.pauses,
                source.fps,
            ) {
                Ok(new_dur) => source.duration = new_dur,
                Err(e) => self.status = format!("Pause trim failed: {e:#}"),
            }
        }

        source.video_path = PathBuf::from("raw.mp4");
        source.events_path = Some(PathBuf::from("events.json"));
        // Store audio tracks by bare filename, beside the video.
        source.audio_paths = source
            .audio_paths
            .iter()
            .filter_map(|p| p.file_name().map(PathBuf::from))
            .collect();

        let mut project = Project::new(self.project_name.clone(), source);
        let cfg = AutoZoomConfig {
            zoom: self.autozoom_factor as f64,
            ..Default::default()
        };
        let n = ops::regenerate_autozoom(&mut project, &self.project_dir, &cfg).unwrap_or(0);
        let _ = project.save(self.project_dir.join("project.aperture"));

        self.enter_editor(project, ctx);
        self.status = format!("Recorded and generated {n} auto-zoom(s). Style it, then Export.");
    }

    fn open_project(&mut self, dir: &Path) {
        let file = if dir.is_dir() {
            dir.join("project.aperture")
        } else {
            dir.to_path_buf()
        };
        match Project::load(&file) {
            Ok(project) => {
                self.project_dir = file.parent().unwrap_or(Path::new(".")).to_path_buf();
                self.project_name = project.name.clone();
                self.enter_editor(project, &egui::Context::default());
                self.status = format!("Opened {}", file.display());
            }
            Err(e) => self.status = format!("Could not open: {e:#}"),
        }
    }

    fn enter_editor(&mut self, project: Project, _ctx: &egui::Context) {
        self.stop_meter();
        self.source_size = (project.source.size.width as f64, project.source.size.height as f64);
        self.out_height = project.output.height;
        self.load_style_ui(&project);
        self.poster = None; // regenerated lazily in editor_ui
        self.project = Some(project);
        self.screen = Screen::Editor;
    }

    // ---- Editor ----------------------------------------------------------

    fn editor_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.project.is_none() {
            ui.label("No project loaded.");
            return;
        }
        self.ensure_poster(ctx);

        egui::SidePanel::right("controls")
            .resizable(false)
            .default_width(330.0)
            .frame(
                egui::Frame::none()
                    .fill(HEADER)
                    .inner_margin(egui::Margin::same(14.0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.controls_ui(ui));
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG).inner_margin(egui::Margin::same(14.0)))
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.center_tab, CenterTab::Edit, "  ✎ Edit  ");
                    ui.selectable_value(&mut self.center_tab, CenterTab::Preview, "  ▶ Preview  ");
                });
                ui.add_space(10.0);
                match self.center_tab {
                    CenterTab::Edit => self.edit_canvas_ui(ui),
                    CenterTab::Preview => self.player_ui(ui, ctx),
                }
            });
    }

    fn controls_ui(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;

        ui.add_space(2.0);
        section_heading(ui, "Auto-zoom");
        ui.horizontal(|ui| {
            ui.add(egui::Slider::new(&mut self.autozoom_factor, 1.2..=3.0).text("zoom"));
        });
        if ui.button("Regenerate auto-zoom").clicked() {
            let cfg = AutoZoomConfig {
                zoom: self.autozoom_factor as f64,
                ..Default::default()
            };
            let dir = self.project_dir.clone();
            if let Some(p) = self.project.as_mut() {
                match ops::regenerate_autozoom(p, &dir, &cfg) {
                    Ok(n) => self.status = format!("{n} auto-zoom segment(s)."),
                    Err(e) => self.status = format!("Auto-zoom failed: {e:#}"),
                }
            }
            dirty = true;
        }
        if let Some(p) = &self.project {
            ui.label(
                egui::RichText::new(format!(
                    "{} zoom segment(s) · {} redaction(s)",
                    p.zooms.len(),
                    p.redactions.len()
                ))
                .weak(),
            );
        }

        ui.add_space(16.0);
        section_heading(ui, "Redaction");
        ui.label(egui::RichText::new("Drag on the preview to add.").color(TEXT_WEAK));
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.redaction_style, RedactionStyle::Blur, "Blur");
            ui.selectable_value(&mut self.redaction_style, RedactionStyle::Pixelate, "Pixelate");
            ui.selectable_value(&mut self.redaction_style, RedactionStyle::Black, "Black");
        });
        let mut remove: Option<usize> = None;
        if let Some(p) = &self.project {
            for (i, r) in p.redactions.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}: {:?} {:.0},{:.0} {:.0}×{:.0}",
                        r.id, r.style, r.region.x, r.region.y, r.region.width, r.region.height
                    ));
                    if ui.small_button("✕").clicked() {
                        remove = Some(i);
                    }
                });
            }
        }
        if let (Some(i), Some(p)) = (remove, self.project.as_mut()) {
            p.redactions.remove(i);
            dirty = true;
        }

        ui.add_space(16.0);
        section_heading(ui, "Style");
        egui::ComboBox::from_label("Background")
            .selected_text(match self.bg_mode {
                0 => "None",
                1 => "Solid",
                _ => "Gradient",
            })
            .show_ui(ui, |ui| {
                dirty |= ui.selectable_value(&mut self.bg_mode, 0, "None").changed();
                dirty |= ui.selectable_value(&mut self.bg_mode, 1, "Solid").changed();
                dirty |= ui.selectable_value(&mut self.bg_mode, 2, "Gradient").changed();
            });
        match self.bg_mode {
            1 => {
                dirty |= ui.color_edit_button_srgb(&mut self.solid).changed();
            }
            2 => {
                ui.horizontal(|ui| {
                    dirty |= ui.color_edit_button_srgb(&mut self.grad_from).changed();
                    ui.label("→");
                    dirty |= ui.color_edit_button_srgb(&mut self.grad_to).changed();
                });
            }
            _ => {}
        }

        if let Some(p) = self.project.as_mut() {
            dirty |= ui
                .add(egui::Slider::new(&mut p.style.padding, 0.0..=0.2).text("padding"))
                .changed();
            dirty |= ui
                .add(egui::Slider::new(&mut p.style.shadow, 0.0..=1.0).text("shadow"))
                .changed();
        }

        ui.add_space(16.0);
        section_heading(ui, "Output");
        if let Some(p) = self.project.as_mut() {
            ui.horizontal(|ui| {
                dirty |= ui
                    .selectable_value(&mut p.output.aspect, Aspect::Landscape, "16:9")
                    .changed();
                dirty |= ui
                    .selectable_value(&mut p.output.aspect, Aspect::Portrait, "9:16")
                    .changed();
                dirty |= ui
                    .selectable_value(&mut p.output.aspect, Aspect::Square, "1:1")
                    .changed();
            });
            egui::ComboBox::from_label("height")
                .selected_text(format!("{}p", self.out_height))
                .show_ui(ui, |ui| {
                    for h in [720u32, 1080, 1440, 2160] {
                        if ui.selectable_value(&mut self.out_height, h, format!("{h}p")).changed() {
                            dirty = true;
                        }
                    }
                });
            p.output.height = self.out_height;
        }

        ui.add_space(18.0);
        let can_export = !self.exporting && self.project.is_some();
        if ui
            .add_enabled(
                can_export,
                cta_button("⬇  Export video…", ACCENT, Vec2::new(220.0, 42.0)),
            )
            .clicked()
        {
            self.begin_export();
        }
        if let Some(out) = self.last_export.clone() {
            let label = out
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| out.display().to_string());
            if ui.button(format!("▶ Open {label}")).clicked() {
                open_file(&out);
            }
            if ui.button("📂 Open containing folder").clicked() {
                reveal_in_folder(&out);
            }
        }

        if dirty {
            self.apply_style();
            self.save();
        }
    }

    fn edit_canvas_ui(&mut self, ui: &mut egui::Ui) {
        let (sw, sh) = self.source_size;
        let avail = ui.available_size();
        // Fit the source aspect into the available area.
        let scale = (avail.x / sw as f32).min((avail.y - 8.0) / sh as f32).max(0.05);
        let size = Vec2::new(sw as f32 * scale, sh as f32 * scale);
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let painter = ui.painter_at(rect);

        if let Some(tex) = &self.poster {
            painter.image(
                tex.id(),
                rect,
                ERect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            painter.rect_filled(rect, 0.0, Color32::from_gray(24));
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "preview unavailable",
                egui::FontId::proportional(16.0),
                Color32::GRAY,
            );
        }

        let to_screen = |x: f64, y: f64| -> Pos2 {
            Pos2::new(
                rect.left() + (x / sw) as f32 * rect.width(),
                rect.top() + (y / sh) as f32 * rect.height(),
            )
        };

        // Draw existing zoom targets + redactions.
        if let Some(p) = &self.project {
            for z in &p.zooms {
                let a = to_screen(z.target.x, z.target.y);
                let b = to_screen(z.target.x + z.target.width, z.target.y + z.target.height);
                painter.rect_stroke(
                    ERect::from_min_max(a, b),
                    0.0,
                    Stroke::new(1.5, Color32::from_rgb(90, 170, 255)),
                );
            }
            for r in &p.redactions {
                let a = to_screen(r.region.x, r.region.y);
                let b = to_screen(r.region.x + r.region.width, r.region.y + r.region.height);
                let rr = ERect::from_min_max(a, b);
                painter.rect_filled(rr, 0.0, Color32::from_rgba_unmultiplied(255, 60, 60, 60));
                painter.rect_stroke(rr, 0.0, Stroke::new(1.5, Color32::from_rgb(255, 80, 80)));
            }
        }

        // Drag-to-draw a new redaction.
        if resp.drag_started() {
            self.draw_start = resp.interact_pointer_pos();
        }
        if let (Some(start), Some(now)) = (self.draw_start, resp.interact_pointer_pos()) {
            if resp.dragged() {
                painter.rect_stroke(
                    ERect::from_two_pos(start, now),
                    0.0,
                    Stroke::new(1.5, Color32::WHITE),
                );
            }
        }
        if resp.drag_stopped() {
            if let (Some(start), Some(end)) = (self.draw_start.take(), resp.interact_pointer_pos()) {
                let to_src = |p: Pos2| -> (f64, f64) {
                    let fx = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
                    let fy = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0) as f64;
                    (fx * sw, fy * sh)
                };
                let (x0, y0) = to_src(start);
                let (x1, y1) = to_src(end);
                let region = SRect::new(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs());
                if region.width > 6.0 && region.height > 6.0 {
                    let style = self.redaction_style;
                    if let Some(p) = self.project.as_mut() {
                        let id = ops::add_redaction(p, region, style, None);
                        self.status = format!("Added redaction {id}.");
                    }
                    self.save();
                }
            }
        }

        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(
                "Blue = auto/manual zoom framing · Red = redaction (drag to add more)",
            )
            .weak(),
        );
    }

    // ---- preview player --------------------------------------------------

    fn player_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let label = if self.preview.is_some() {
                "↻ Rebuild preview"
            } else {
                "Build preview"
            };
            if ui
                .add_enabled(!self.building_preview, egui::Button::new(label))
                .clicked()
            {
                self.build_preview();
            }
            if self.building_preview {
                ui.spinner();
                ui.label("Rendering proxy…");
            } else {
                ui.label(
                    egui::RichText::new("Low-res proxy of the exact final render").weak(),
                );
            }
        });
        ui.separator();

        let Some(clip) = self.preview.clone() else {
            if !self.building_preview {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.label("No preview yet.");
                    ui.label(
                        egui::RichText::new("Click “Build preview” to render and play it here.")
                            .weak(),
                    );
                });
            }
            return;
        };
        if clip.frame_count == 0 {
            ui.label("Preview produced no frames.");
            return;
        }

        let dur = self.project.as_ref().map(|p| p.source.duration).unwrap_or(0.0);

        // Advance the playback clock.
        if self.playing {
            let now = Instant::now();
            if let Some(prev) = self.last_tick {
                self.play_pos += now.duration_since(prev).as_secs_f64();
            }
            self.last_tick = Some(now);
            if self.play_pos >= dur {
                self.play_pos = dur;
                self.playing = false;
                self.stop_preview_audio();
            }
        } else {
            self.last_tick = None;
        }

        // Pick + lazily load the current frame.
        let idx = ((self.play_pos * clip.fps) as usize).min(clip.frame_count - 1);
        if self.cur_frame.as_ref().map(|(i, _)| *i) != Some(idx) {
            if let Some(tex) = load_frame(ctx, &clip.dir, idx) {
                self.cur_frame = Some((idx, tex));
            }
        }

        // Draw the frame, fit to the available area.
        if let Some((_, tex)) = &self.cur_frame {
            let ts = tex.size_vec2();
            let avail = ui.available_size();
            let scale = (avail.x / ts.x).min((avail.y - 48.0) / ts.y).max(0.05);
            let size = ts * scale;
            ui.vertical_centered(|ui| {
                ui.add(egui::Image::new((tex.id(), size)));
            });
        }

        // Transport controls.
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let sym = if self.playing { "⏸" } else { "▶" };
            if ui.button(sym).clicked() {
                if self.play_pos >= dur {
                    self.play_pos = 0.0;
                }
                self.playing = !self.playing;
                self.last_tick = None;
                if self.playing {
                    self.start_preview_audio();
                } else {
                    self.stop_preview_audio();
                }
            }
            let mut pos = self.play_pos;
            if ui
                .add(egui::Slider::new(&mut pos, 0.0..=dur.max(0.001)).show_value(false))
                .changed()
            {
                self.play_pos = pos;
                self.playing = false;
                self.stop_preview_audio();
            }
            ui.label(format!("{:.1} / {:.1}s", self.play_pos, dur));
            if self.preview_audio.is_some() {
                ui.label(egui::RichText::new("🔊").small());
            }
        });
    }

    fn build_preview(&mut self) {
        if self.project.is_none() {
            return;
        }
        self.apply_style();
        self.save();

        let dir = self.project_dir.join("preview");
        let _ = std::fs::create_dir_all(&dir);
        clear_pngs(&dir);

        let project = self.project.as_ref().unwrap();
        let mut proxy = ops::with_resolved_paths(project, &self.project_dir);
        proxy.output.height = proxy.output.height.min(480);
        let fps = (project.output.fps.min(24.0)).max(1.0);
        let pattern = dir.join("%05d.png").display().to_string();

        let (tx, rx) = channel();
        let dir_for_thread = dir.clone();
        std::thread::spawn(move || {
            let res = aperture_render::export_frames(&proxy, &pattern, fps)
                .map(|_| {
                    // Mix captured audio into a single WAV the player can play.
                    let audio =
                        mix_audio_to_wav(&proxy.source.audio_paths, &dir_for_thread.join("audio.wav"));
                    PreviewClip {
                        frame_count: count_pngs(&dir_for_thread),
                        dir: dir_for_thread,
                        fps,
                        audio,
                    }
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        self.preview_rx = Some(rx);
        self.building_preview = true;
        self.preview = None;
        self.cur_frame = None;
        self.play_pos = 0.0;
        self.playing = false;
        self.stop_preview_audio();
        self.preview_audio = None;
        self.status = "Building preview…".into();
    }

    fn poll_preview(&mut self) {
        if let Some(rx) = &self.preview_rx {
            if let Ok(res) = rx.try_recv() {
                self.building_preview = false;
                self.preview_rx = None;
                match res {
                    Ok(clip) => {
                        let sound = if clip.audio.is_some() { " + audio" } else { "" };
                        self.status =
                            format!("Preview ready ({} frames{sound}).", clip.frame_count);
                        self.preview_audio = clip.audio.clone();
                        self.preview = Some(clip);
                    }
                    Err(e) => self.status = format!("Preview failed: {e}"),
                }
            }
        }
    }

    // ---- preview audio ---------------------------------------------------

    /// Lazily open the default audio output, returning a playback handle.
    fn audio_out_handle(&mut self) -> Option<rodio::OutputStreamHandle> {
        if self.audio_out.is_none() {
            match rodio::OutputStream::try_default() {
                Ok(pair) => self.audio_out = Some(pair),
                Err(e) => {
                    self.status = format!("Audio output unavailable: {e}");
                    return None;
                }
            }
        }
        self.audio_out.as_ref().map(|(_, h)| h.clone())
    }

    /// Start (or restart) preview audio from the current `play_pos`.
    fn start_preview_audio(&mut self) {
        use rodio::Source;
        self.stop_preview_audio();
        let Some(path) = self.preview_audio.clone() else {
            return;
        };
        let pos = self.play_pos.max(0.0);
        let Some(handle) = self.audio_out_handle() else {
            return;
        };
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => return,
        };
        let decoder = match rodio::Decoder::new_wav(std::io::BufReader::new(file)) {
            Ok(d) => d,
            Err(_) => return,
        };
        let sink = match rodio::Sink::try_new(&handle) {
            Ok(s) => s,
            Err(_) => return,
        };
        sink.append(decoder.skip_duration(std::time::Duration::from_secs_f64(pos)));
        sink.play();
        self.audio_sink = Some(sink);
    }

    /// Stop preview audio (dropping the sink halts playback).
    fn stop_preview_audio(&mut self) {
        self.audio_sink = None;
    }

    // ---- helpers ---------------------------------------------------------

    fn ensure_poster(&mut self, ctx: &egui::Context) {
        if self.poster.is_some() || self.project.is_none() {
            return;
        }
        let dir = self.project_dir.clone();
        let raw = dir.join("raw.mp4");
        let png = dir.join("poster.png");
        if let Some((rgba, w, h)) = extract_poster(&raw, &png) {
            let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
            self.poster = Some(ctx.load_texture("poster", image, egui::TextureOptions::LINEAR));
        }
    }

    fn load_style_ui(&mut self, project: &Project) {
        match &project.style.background {
            Background::None => self.bg_mode = 0,
            Background::Solid { color } => {
                self.bg_mode = 1;
                self.solid = hex_to_rgb(color).unwrap_or(self.solid);
            }
            Background::Gradient { from, to } => {
                self.bg_mode = 2;
                self.grad_from = hex_to_rgb(from).unwrap_or(self.grad_from);
                self.grad_to = hex_to_rgb(to).unwrap_or(self.grad_to);
            }
            Background::Image { .. } => self.bg_mode = 2,
        }
    }

    fn apply_style(&mut self) {
        let bg = match self.bg_mode {
            0 => Background::None,
            1 => Background::Solid {
                color: rgb_to_hex(self.solid),
            },
            _ => Background::Gradient {
                from: rgb_to_hex(self.grad_from),
                to: rgb_to_hex(self.grad_to),
            },
        };
        if let Some(p) = self.project.as_mut() {
            p.style.background = bg;
        }
    }

    fn save(&self) {
        if let Some(p) = &self.project {
            let _ = p.save(self.project_dir.join("project.aperture"));
        }
    }

    /// Unix-second id for this recording session — the key that ties an export
    /// back to its `recordings/<slug>-<stamp>` folder and its telemetry. Parsed
    /// from the project dir name, falling back to the current time.
    fn session_stamp(&self) -> i64 {
        self.project_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit('-').next())
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&s| s > 1_000_000_000)
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            })
    }

    fn begin_export(&mut self) {
        if self.project.is_none() {
            return;
        }
        self.apply_style();
        self.save();
        // Default name: ISO-8601 (local) date + "recording" + the session id.
        // The id is the recording folder's unix-second stamp, which also matches
        // telemetry.json's started_wall_ms — so an exported file traces straight
        // back to its recording and telemetry.
        let stamp = self.session_stamp();
        let date = chrono::Local
            .timestamp_opt(stamp, 0)
            .single()
            .unwrap_or_else(chrono::Local::now)
            .format("%Y-%m-%d");
        let default_name = format!("{date} recording {stamp}.mp4");
        let Some(out) = rfd::FileDialog::new()
            .set_file_name(default_name)
            .add_filter("MP4 video", &["mp4"])
            .save_file()
        else {
            return;
        };
        let resolved =
            ops::with_resolved_paths(self.project.as_ref().unwrap(), &self.project_dir);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let res = aperture_render::export(&resolved, &out)
                .map(|_| out.clone())
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        self.export_rx = Some(rx);
        self.exporting = true;
        self.status = "Rendering… (ffmpeg)".into();
    }

    fn poll_export(&mut self) {
        if let Some(rx) = &self.export_rx {
            if let Ok(res) = rx.try_recv() {
                self.exporting = false;
                self.export_rx = None;
                match res {
                    Ok(path) => {
                        self.status = format!("Exported {}", path.display());
                        self.last_export = Some(path);
                    }
                    Err(e) => self.status = format!("Export failed: {e}"),
                }
            }
        }
    }
}

// ---- free functions -------------------------------------------------------

/// Hide (or unhide) the window from screen-capture APIs. On Windows this uses
/// `WDA_EXCLUDEFROMCAPTURE`, so the controller stays visible to the user but is
/// skipped by ffmpeg's gdigrab. Best-effort — a failure just leaves the bar
/// visible in the recording. No-op on other platforms for now.
#[cfg(windows)]
fn set_capture_excluded(frame: &eframe::Frame, on: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };

    let Ok(handle) = frame.window_handle() else {
        return;
    };
    if let RawWindowHandle::Win32(h) = handle.as_raw() {
        let hwnd = HWND(h.hwnd.get() as *mut core::ffi::c_void);
        let affinity = if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, affinity);
        }
    }
}

#[cfg(not(windows))]
fn set_capture_excluded(_frame: &eframe::Frame, _on: bool) {}

/// Ask DWM to paint the window's title bar in dark mode, so the OS chrome
/// matches our dark theme instead of the system's (possibly light) default.
#[cfg(windows)]
fn set_dark_titlebar(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{BOOL, HWND, TRUE};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};

    let Ok(handle) = frame.window_handle() else {
        return;
    };
    if let RawWindowHandle::Win32(h) = handle.as_raw() {
        let hwnd = HWND(h.hwnd.get() as *mut core::ffi::c_void);
        let on: BOOL = TRUE;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &on as *const BOOL as *const core::ffi::c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
fn set_dark_titlebar(_frame: &eframe::Frame) {}

// ---- recording-controller icons (all vector-drawn) ------------------------

/// Which glyph a controller button paints.
#[derive(Clone, Copy)]
enum Icon {
    Stop,
    Pause,
    Play,
    Reload,
    Trash,
}

/// Arm `kind`, or disarm if it's already the armed action (click-again cancels).
fn toggle_confirm(current: Option<Confirm>, kind: Confirm) -> Option<Confirm> {
    if current == Some(kind) {
        None
    } else {
        Some(kind)
    }
}

/// Lighten a colour channel-wise (used for button hover).
fn lighten(c: Color32, amt: u8) -> Color32 {
    Color32::from_rgb(
        c.r().saturating_add(amt),
        c.g().saturating_add(amt),
        c.b().saturating_add(amt),
    )
}

/// A large filled rounded-square action button with a white vector icon.
fn big_button(ui: &mut egui::Ui, fill: Color32, icon: Icon) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(41.0, 38.0), Sense::click());
    let fill = if resp.hovered() { lighten(fill, 22) } else { fill };
    let white = Color32::from_rgb(245, 245, 247);
    let painter = ui.painter();
    painter.rect_filled(rect, Rounding::same(11.0), fill);
    match icon {
        Icon::Stop => {
            let s = rect.height() * 0.40;
            let sq = ERect::from_center_size(rect.center(), Vec2::splat(s));
            painter.rect_filled(sq, Rounding::same(4.0), white);
        }
        Icon::Pause => draw_pause(painter, rect, white),
        Icon::Play => draw_play(painter, rect, white),
        _ => {}
    }
    resp
}

/// A borderless icon-only button (restart, trash) that brightens on hover.
fn icon_button(ui: &mut egui::Ui, icon: Icon) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(28.0, 21.0), Sense::click());
    let col = if resp.hovered() {
        Color32::from_rgb(238, 238, 242)
    } else {
        Color32::from_rgb(178, 180, 188)
    };
    let painter = ui.painter();
    match icon {
        Icon::Reload => draw_reload(painter, rect, col),
        Icon::Trash => draw_trash(painter, rect, col),
        _ => {}
    }
    resp
}

/// Two rounded vertical bars (pause).
fn draw_pause(p: &egui::Painter, rect: ERect, col: Color32) {
    let c = rect.center();
    let bar_h = rect.height() * 0.42;
    let (bar_w, gap) = (4.0, 4.0);
    let off = (bar_w + gap) / 2.0;
    for dx in [-off, off] {
        let br = ERect::from_center_size(c + Vec2::new(dx, 0.0), Vec2::new(bar_w, bar_h));
        p.rect_filled(br, Rounding::same(1.8), col);
    }
}

/// A right-pointing triangle (resume/play).
fn draw_play(p: &egui::Painter, rect: ERect, col: Color32) {
    let c = rect.center();
    let s = rect.height() * 0.44;
    let pts = vec![
        c + Vec2::new(-s * 0.34, -s * 0.5),
        c + Vec2::new(-s * 0.34, s * 0.5),
        c + Vec2::new(s * 0.5, 0.0),
    ];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

/// A clockwise circular arrow (restart), gap at top with an arrowhead.
fn draw_reload(p: &egui::Painter, rect: ERect, col: Color32) {
    let c = rect.center();
    let r = rect.height().min(rect.width()) * 0.34;
    let a0 = (-35.0f32).to_radians();
    let sweep = (300.0f32).to_radians();
    let n = 48;
    let pts: Vec<Pos2> = (0..=n)
        .map(|i| {
            let a = a0 + sweep * (i as f32 / n as f32);
            c + Vec2::new(a.cos() * r, a.sin() * r)
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(1.7, col)));
    // Arrowhead at the arc's end, aligned to the clockwise tangent.
    let ae = a0 + sweep;
    let end = c + Vec2::new(ae.cos() * r, ae.sin() * r);
    let tan = Vec2::new(-ae.sin(), ae.cos()).normalized();
    let nor = Vec2::new(tan.y, -tan.x);
    let ah = 3.9;
    let tip = end + tan * (ah * 0.9);
    let back = end - tan * (ah * 0.5);
    let pts = vec![tip, back + nor * ah, back - nor * ah];
    p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
}

/// A thin trash-can outline (cancel & delete).
fn draw_trash(p: &egui::Painter, rect: ERect, col: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.35, col);
    let h = rect.height() * 0.80;
    let bw = h * 0.60;
    let half = bw / 2.0;
    let (top, bot) = (c.y - h / 2.0, c.y + h / 2.0);
    let lid_y = top + h * 0.20;
    // Handle above the lid.
    let hh = bw * 0.20;
    p.line_segment(
        [Pos2::new(c.x - hh, top + h * 0.04), Pos2::new(c.x + hh, top + h * 0.04)],
        stroke,
    );
    // Lid, a touch wider than the body.
    p.line_segment(
        [Pos2::new(c.x - half - 2.0, lid_y), Pos2::new(c.x + half + 2.0, lid_y)],
        stroke,
    );
    // Open-topped, slightly tapered body.
    let body_top = lid_y + h * 0.04;
    let tl = Pos2::new(c.x - half * 0.88, body_top);
    let tr = Pos2::new(c.x + half * 0.88, body_top);
    let bl = Pos2::new(c.x - half * 0.66, bot);
    let br = Pos2::new(c.x + half * 0.66, bot);
    p.add(Shape::line(vec![tl, bl, br, tr], stroke));
    // Two inner ribs.
    let rib = Stroke::new(1.05, col);
    let (ry0, ry1) = (body_top + h * 0.12, bot - h * 0.10);
    for dx in [-bw * 0.16, bw * 0.16] {
        p.line_segment([Pos2::new(c.x + dx, ry0), Pos2::new(c.x + dx, ry1)], rib);
    }
}

fn new_project_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let slug: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    recordings_root().join(format!("{slug}-{stamp}"))
}

/// Where recordings live.
///
/// Prefers `./recordings` when the working directory is somewhere we can
/// actually write — that keeps `cargo run` and the CLI putting projects in the
/// same familiar place. Launched from Finder as a bundled `.app` the working
/// directory is `/`, so fall back to a real user-writable location instead of
/// failing to create the project folder.
fn recordings_root() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        let writable = cwd.parent().is_some()
            && !cwd
                .metadata()
                .map(|m| m.permissions().readonly())
                .unwrap_or(true);
        if writable {
            return cwd.join("recordings");
        }
    }
    // `~/Movies/Aperture` on macOS, `~/Aperture` elsewhere; `./recordings` if
    // we cannot even resolve a home directory.
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if cfg!(target_os = "macos") => home.join("Movies").join("Aperture"),
        Some(home) => home.join("Aperture"),
        None => PathBuf::from("recordings"),
    }
}

/// Where the sticky recording-controller position is remembered between runs.
fn ctrl_pos_path() -> PathBuf {
    recordings_root().join("controller-pos.txt")
}

/// Load the last controller position (`"x,y"`), if one was saved.
fn load_ctrl_pos() -> Option<Pos2> {
    let s = std::fs::read_to_string(ctrl_pos_path()).ok()?;
    let (x, y) = s.trim().split_once(',')?;
    Some(Pos2::new(x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// Persist the controller position so future recordings dock there too.
fn save_ctrl_pos(p: Pos2) {
    let _ = std::fs::create_dir_all(recordings_root());
    let _ = std::fs::write(ctrl_pos_path(), format!("{},{}", p.x, p.y));
}

/// Extract the first frame to `png` via ffmpeg and decode it to RGBA.
fn extract_poster(raw: &Path, png: &Path) -> Option<(Vec<u8>, usize, usize)> {
    if !raw.exists() {
        return None;
    }
    let ok = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(raw)
        .args(["-frames:v", "1"])
        .arg(png)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return None;
    }
    let img = image::open(png).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    Some((img.into_raw(), w, h))
}

const ACCENT: Color32 = Color32::from_rgb(90, 170, 255);

// ---- Design system --------------------------------------------------------
// A dark palette derived from the recording-bar vocabulary: layered charcoals
// (body < header < card), a soft border, light text, and the record red.
const BG: Color32 = Color32::from_rgb(20, 20, 23); // window / central body
const HEADER: Color32 = Color32::from_rgb(30, 30, 34); // top + status bars
const CARD: Color32 = Color32::from_rgb(38, 38, 43); // panels, inputs, buttons
const CARD_HOVER: Color32 = Color32::from_rgb(50, 50, 57);
const BORDER: Color32 = Color32::from_rgb(54, 54, 62);
const TEXT: Color32 = Color32::from_rgb(233, 233, 238);
const TEXT_WEAK: Color32 = Color32::from_rgb(150, 152, 160);
const RECORD_RED: Color32 = Color32::from_rgb(228, 68, 41);

// Recording-controller geometry (logical points).
const CTRL_PILL_W: f32 = 60.0;
const CTRL_PILL_H: f32 = 224.0;
const CTRL_CHIP_W: f32 = 68.0;
const CTRL_CHIP_GAP: f32 = 7.0;

/// Install the app-wide dark theme: palette, widget styling, rounding, spacing,
/// and type scale. The recording controller paints itself, so this governs the
/// main window (home + editor).
fn apply_theme(ctx: &egui::Context) {
    use egui::{FontId, Margin, TextStyle};

    // Force dark regardless of the OS theme — and do it first, so the custom
    // visuals below land in the dark slot (not whatever the system picked).
    ctx.set_theme(egui::ThemePreference::Dark);

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_rounding = Rounding::same(12.0);
    v.extreme_bg_color = Color32::from_rgb(15, 15, 17); // text-edit / slider trough
    v.faint_bg_color = Color32::from_rgb(30, 30, 34); // striped rows
    v.hyperlink_color = ACCENT;
    v.selection = egui::style::Selection {
        bg_fill: Color32::from_rgba_unmultiplied(90, 170, 255, 70),
        stroke: Stroke::new(1.0, ACCENT),
    };

    let round = Rounding::same(8.0);
    let set = |w: &mut egui::style::WidgetVisuals,
               bg: Color32,
               stroke: Color32,
               fg: Color32| {
        w.bg_fill = bg;
        w.weak_bg_fill = bg;
        w.bg_stroke = Stroke::new(1.0, stroke);
        w.fg_stroke = Stroke::new(1.0, fg);
        w.rounding = round;
    };
    set(&mut v.widgets.noninteractive, CARD, BORDER, TEXT);
    set(&mut v.widgets.inactive, CARD, BORDER, TEXT);
    set(&mut v.widgets.hovered, CARD_HOVER, Color32::from_rgb(92, 92, 102), TEXT);
    set(&mut v.widgets.active, Color32::from_rgb(60, 60, 68), ACCENT, TEXT);
    set(&mut v.widgets.open, CARD_HOVER, BORDER, TEXT);
    // Labels/read-only text shouldn't be boxed in the card fill.
    v.widgets.noninteractive.bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;

    ctx.style_mut(|s| {
        s.visuals = v;
        s.spacing.item_spacing = Vec2::new(10.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 7.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.window_margin = Margin::same(0.0);
        s.text_styles = [
            (TextStyle::Heading, FontId::proportional(21.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
    });
}

/// A rounded, bordered content card in the panel-vocabulary.
fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::none()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .rounding(Rounding::same(12.0))
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, add)
        .inner
}

/// A small, bright section heading used at the top of a card.
fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(13.0).strong().color(TEXT));
    ui.add_space(8.0);
}

/// A filled, rounded call-to-action button (record red, export blue, …).
fn cta_button(label: &str, fill: Color32, size: Vec2) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(label)
            .size(15.0)
            .strong()
            .color(Color32::from_rgb(245, 245, 247)),
    )
    .fill(fill)
    .min_size(size)
    .rounding(Rounding::same(10.0))
}

/// Decode a PNG file into an egui texture.
fn load_png(ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
    let img = image::open(path).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let color = egui::ColorImage::from_rgba_unmultiplied([w, h], &img.into_raw());
    Some(ctx.load_texture("thumb", color, egui::TextureOptions::LINEAR))
}

/// Trim a string to `max` chars with an ellipsis.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Load preview frame `idx` (0-based; files are 1-based `%05d.png`) as a texture.
fn load_frame(ctx: &egui::Context, dir: &Path, idx: usize) -> Option<egui::TextureHandle> {
    let path = dir.join(format!("{:05}.png", idx + 1));
    let img = image::open(&path).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let color = egui::ColorImage::from_rgba_unmultiplied([w, h], &img.into_raw());
    Some(ctx.load_texture("preview-frame", color, egui::TextureOptions::LINEAR))
}

fn count_pngs(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
                .count()
        })
        .unwrap_or(0)
}

fn clear_pngs(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "png") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Mix captured audio tracks into a single 16-bit PCM WAV (48 kHz) that rodio
/// can play. Returns the output path if audio was produced. `inputs` must be
/// resolved (absolute or cwd-relative) paths.
fn mix_audio_to_wav(inputs: &[PathBuf], out: &Path) -> Option<PathBuf> {
    if inputs.is_empty() {
        return None;
    }
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    for path in inputs {
        cmd.arg("-i").arg(path);
    }
    if inputs.len() == 1 {
        cmd.args(["-map", "0:a", "-ar", "48000", "-c:a", "pcm_s16le"]);
    } else {
        let mut fc = String::new();
        for k in 0..inputs.len() {
            fc += &format!("[{k}:a]aresample=48000[a{k}];");
        }
        for k in 0..inputs.len() {
            fc += &format!("[a{k}]");
        }
        fc += &format!("amix=inputs={}:normalize=0[aout]", inputs.len());
        cmd.args(["-filter_complex", &fc, "-map", "[aout]", "-c:a", "pcm_s16le"]);
    }
    cmd.arg(out);
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if ok && out.exists() {
        Some(out.to_path_buf())
    } else {
        None
    }
}

fn hex_to_rgb(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#').unwrap_or(s);
    if h.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&h[0..2], 16).ok()?,
        u8::from_str_radix(&h[2..4], 16).ok()?,
        u8::from_str_radix(&h[4..6], 16).ok()?,
    ])
}

fn rgb_to_hex(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn open_file(path: &Path) {
    // Windows: `cmd /C start "" <path>` opens with the default handler.
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("open").arg(path).spawn();
}

/// Open the file's containing folder with the file itself highlighted.
fn reveal_in_folder(path: &Path) {
    #[cfg(windows)]
    {
        // `explorer /select,"<path>"` opens the folder and selects the file.
        // raw_arg keeps explorer's exact `/select,"…"` syntax intact even when
        // the path contains spaces (the default export name does).
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}
