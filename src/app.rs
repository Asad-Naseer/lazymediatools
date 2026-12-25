//! egui front-end: a sidebar for navigating sections plus the Home and placeholder pages.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin,
    RichText, Sense, Stroke, StrokeKind, Vec2,
};

use crate::editor;
use crate::ffmpeg::{self, FfmpegStatus, ToolInfo};
use crate::image::{
    self, ExportChoice, ExportOutcome, ExportRequest, ImageFormat, ImageInfo, ResizePreset,
};
use crate::tools::{self, APP_VERSION, Section, ToolPage};
use crate::update;
use crate::video::{self, HeightPreset, VideoFormat, VideoInfo};

const ACCENT_DARK: Color32 = Color32::from_rgb(0x3D, 0xDC, 0x84);
const ACCENT_LIGHT: Color32 = Color32::from_rgb(0x15, 0x80, 0x3D);
const WARN_AMBER: Color32 = Color32::from_rgb(0xF5, 0xA5, 0x24);
const WARN_LIGHT: Color32 = Color32::from_rgb(0xB4, 0x53, 0x09);
const OFFLINE_DARK: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);
const OFFLINE_LIGHT: Color32 = Color32::from_rgb(0xB9, 0x1C, 0x1C);
const OFFLINE_FEEDBACK: Duration = Duration::from_secs(5);

pub struct LazyMediaApp {
    section: Section,
    theme: egui::ThemePreference,
    applied_theme: egui::Theme,
    system_theme: Arc<Mutex<Option<egui::Theme>>>,
    ffmpeg: FfmpegStatus,
    image: ImageState,
    video: VideoState,
    editor: EditorState,
    last_save_dir: Option<PathBuf>,
    runtime_recheck: Option<Instant>,
    update: UpdateState,
}

enum UpdateEvent {
    Checked(Option<update::ReleaseInfo>),
    Downloaded(PathBuf),
}

#[derive(Clone)]
enum UpdateRetry {
    Check,
    Download(update::ReleaseInfo),
}

enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available(update::ReleaseInfo),
    Downloading(update::ReleaseInfo),
    Offline { until: Instant, message: String },
    Failed { message: String, retry: UpdateRetry },
}

struct UpdateState {
    phase: UpdatePhase,
    receiver: Option<Receiver<Result<UpdateEvent, update::UpdateError>>>,
}

impl UpdateState {
    fn new() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            receiver: None,
        }
    }
}

struct TargetSizeState {
    target_bytes: u64,
    target_input: String,
    target_unit: SizeUnit,
    target_input_error: bool,
}

impl TargetSizeState {
    fn new() -> Self {
        Self {
            target_bytes: 0,
            target_input: String::new(),
            target_unit: SizeUnit::Kilobytes,
            target_input_error: false,
        }
    }

    fn load(&mut self, size_bytes: u64) {
        self.target_bytes = size_bytes;
        self.target_unit = SizeUnit::auto(size_bytes);
        self.target_input = format_target_value(size_bytes, self.target_unit);
        self.target_input_error = false;
    }
}

struct ImageState {
    info: Option<ImageInfo>,
    target: TargetSizeState,
    import_error: Option<String>,
    last_export: Option<ExportOutcome>,
    dialog: Option<ExportDialogState>,
    job: Option<Receiver<Result<ExportOutcome, image::ExportFailure>>>,
}

impl ImageState {
    fn new() -> Self {
        Self {
            info: None,
            target: TargetSizeState::new(),
            import_error: None,
            last_export: None,
            dialog: None,
            job: None,
        }
    }
}

struct VideoState {
    info: Option<VideoInfo>,
    target: TargetSizeState,
    import_error: Option<String>,
    last_export: Option<video::ExportOutcome>,
    dialog: Option<VideoExportDialogState>,
    job: Option<Receiver<VideoJobMessage>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl VideoState {
    fn new() -> Self {
        Self {
            info: None,
            target: TargetSizeState::new(),
            import_error: None,
            last_export: None,
            dialog: None,
            job: None,
            cancel: None,
        }
    }
}

enum VideoJobMessage {
    Progress(video::ExportProgress),
    Finished(Result<video::ExportOutcome, video::ExportFailure>),
    Cancelled,
}

struct EditorState {
    clips: Vec<editor::Clip>,
    overlays: Vec<editor::Overlay>,
    selected_clip: Option<usize>,
    selected_overlay: Option<usize>,
    playhead: f64,
    import_error: Option<String>,
    format: VideoFormat,
    quality: editor::Quality,
    export_job: Option<Receiver<EditorJobMessage>>,
    export_cancel: Option<Arc<AtomicBool>>,
    export_progress: Option<f32>,
    export_running: bool,
    export_cancelling: bool,
    export_error: Option<String>,
    last_export: Option<editor::ExportOutcome>,
    preview_texture: Option<egui::TextureHandle>,
    preview_texture_key: Option<PreviewKey>,
    preview_job: Option<PreviewJob>,
    preview_generation: u64,
    preview_error: Option<String>,
    preview_last_scrub: Option<Instant>,
    preview_scrubbing: bool,
    timeline_drag: Option<TimelineDrag>,
    preview_drag: Option<PreviewDrag>,
    playing: bool,
    playback: Option<PlaybackJob>,
    render_cache: editor::RenderCache,
    render_dir: Option<PathBuf>,
    render_job: Option<RenderJob>,
    render_cancel: Option<Arc<AtomicBool>>,
    render_progress: Option<f32>,
    render_cancelling: bool,
    render_error: Option<(editor::RenderCacheKey, String)>,
    context_target: Option<ContextTarget>,
    timeline_scroll: f32,
    timeline_pps: f32,
    timeline_view_width: f32,
    undo_stack: Vec<EditorSnapshot>,
    redo_stack: Vec<EditorSnapshot>,
    pending_undo: Option<EditorSnapshot>,
    pending_undo_dirty: bool,
}

impl EditorState {
    fn new() -> Self {
        Self {
            clips: Vec::new(),
            overlays: Vec::new(),
            selected_clip: None,
            selected_overlay: None,
            playhead: 0.0,
            import_error: None,
            format: VideoFormat::Mp4,
            quality: editor::Quality::Balanced,
            export_job: None,
            export_cancel: None,
            export_progress: None,
            export_running: false,
            export_cancelling: false,
            export_error: None,
            last_export: None,
            preview_texture: None,
            preview_texture_key: None,
            preview_job: None,
            preview_generation: 0,
            preview_error: None,
            preview_last_scrub: None,
            preview_scrubbing: false,
            timeline_drag: None,
            preview_drag: None,
            playing: false,
            playback: None,
            render_cache: editor::RenderCache::new(),
            render_dir: None,
            render_job: None,
            render_cancel: None,
            render_progress: None,
            render_cancelling: false,
            render_error: None,
            context_target: None,
            timeline_scroll: 0.0,
            timeline_pps: 30.0,
            timeline_view_width: 640.0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            pending_undo: None,
            pending_undo_dirty: false,
        }
    }

    fn snapshot(&self) -> EditorSnapshot {
        EditorSnapshot {
            clips: self.clips.clone(),
            overlays: self.overlays.clone(),
            selected_clip: self.selected_clip,
            selected_overlay: self.selected_overlay,
            playhead: self.playhead,
        }
    }

    fn restore_snapshot(&mut self, snapshot: EditorSnapshot) {
        self.clips = snapshot.clips;
        self.overlays = snapshot.overlays;
        self.selected_clip = snapshot.selected_clip;
        self.selected_overlay = snapshot.selected_overlay;
        self.playhead = snapshot.playhead;
        self.context_target = None;
        self.timeline_drag = None;
        self.preview_drag = None;
        self.preview_scrubbing = false;
        self.last_export = None;
    }

    fn push_undo_snapshot(&mut self, snapshot: EditorSnapshot) {
        const MAX_UNDO: usize = 64;
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(snapshot);
    }

    fn push_redo_snapshot(&mut self, snapshot: EditorSnapshot) {
        const MAX_REDO: usize = 64;
        if self.redo_stack.len() >= MAX_REDO {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push(snapshot);
    }

    fn mark_pending_undo_dirty(&mut self) {
        self.pending_undo_dirty = true;
        self.redo_stack.clear();
    }

    fn commit_pending_undo(&mut self) {
        let dirty = self.pending_undo_dirty;
        self.pending_undo_dirty = false;
        if dirty && let Some(snapshot) = self.pending_undo.take() {
            self.push_undo_snapshot(snapshot);
            self.redo_stack.clear();
        } else {
            self.pending_undo = None;
        }
    }

    fn begin_undo_gesture(&mut self) {
        self.commit_pending_undo();
        self.pending_undo = Some(self.snapshot());
        self.pending_undo_dirty = false;
    }

    fn finish_undo_gesture(&mut self) {
        self.commit_pending_undo();
    }

    fn record_undo_before_change(&mut self) {
        self.commit_pending_undo();
        let snapshot = self.snapshot();
        self.push_undo_snapshot(snapshot);
        self.redo_stack.clear();
    }

    fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty() || self.pending_undo_dirty
    }

    fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty() && !self.pending_undo_dirty
    }

    fn undo(&mut self) -> bool {
        self.commit_pending_undo();
        let Some(snapshot) = self.undo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.push_redo_snapshot(current);
        self.restore_snapshot(snapshot);
        true
    }

    fn redo(&mut self) -> bool {
        self.commit_pending_undo();
        let Some(snapshot) = self.redo_stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.push_undo_snapshot(current);
        self.restore_snapshot(snapshot);
        true
    }
}

impl Drop for EditorState {
    fn drop(&mut self) {
        if let Some(cancel) = &self.render_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(dir) = self.render_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[derive(Clone)]
struct EditorSnapshot {
    clips: Vec<editor::Clip>,
    overlays: Vec<editor::Overlay>,
    selected_clip: Option<usize>,
    selected_overlay: Option<usize>,
    playhead: f64,
}

enum EditorJobMessage {
    Progress(f32),
    Finished(Result<editor::ExportOutcome, editor::ExportStop>),
}

enum RenderJobMessage {
    Progress(f32),
    Finished {
        key: editor::RenderCacheKey,
        result: Result<PathBuf, editor::ExportStop>,
    },
}

struct RenderJob {
    key: editor::RenderCacheKey,
    receiver: Receiver<RenderJobMessage>,
}

struct PreviewJob {
    key: PreviewKey,
    receiver: Receiver<Result<editor::PreviewFrame, String>>,
}

struct PlaybackJob {
    receiver: Receiver<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    video_child: Arc<Mutex<std::process::Child>>,
    pending_audio: Option<editor::PendingPlaybackAudio>,
    audio: Option<editor::PlaybackAudio>,
    /// Set once the first video frame is ready; the playback clock and audio
    /// start together at that moment so opening frames are not dropped.
    started_at: Option<Instant>,
    start_time: f64,
    fps: u32,
    width: u32,
    height: u32,
    next_frame: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextTarget {
    Clip(usize),
    Overlay(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewKey {
    path: PathBuf,
    seek_ms: i64,
    width: u32,
    height: u32,
}

#[derive(Clone)]
struct PreviewRequest {
    key: PreviewKey,
    clip: editor::Clip,
    local: f64,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
enum TimelineDrag {
    Scrub {
        start_x: f32,
    },
    ClipMove {
        index: usize,
        start_x: f32,
        moved: bool,
    },
    ClipTrimIn {
        index: usize,
        start_x: f32,
        start_scroll: f32,
        origin: f64,
        pps: f32,
    },
    ClipTrimOut {
        index: usize,
        start_x: f32,
        start_scroll: f32,
        origin: f64,
        pps: f32,
    },
    OverlayMove {
        index: usize,
        start_x: f32,
        start_scroll: f32,
        origin: f64,
        pps: f32,
    },
    OverlayTrimStart {
        index: usize,
        start_x: f32,
        start_scroll: f32,
        origin_start: f64,
        origin_end: f64,
        pps: f32,
    },
    OverlayTrimEnd {
        index: usize,
        start_x: f32,
        start_scroll: f32,
        origin_duration: f64,
        pps: f32,
    },
    Scrollbar {
        grab: f32,
    },
}

impl TimelineDrag {
    fn locked_pps(self) -> Option<f32> {
        match self {
            TimelineDrag::ClipTrimIn { pps, .. }
            | TimelineDrag::ClipTrimOut { pps, .. }
            | TimelineDrag::OverlayMove { pps, .. }
            | TimelineDrag::OverlayTrimStart { pps, .. }
            | TimelineDrag::OverlayTrimEnd { pps, .. } => Some(pps),
            TimelineDrag::Scrub { .. }
            | TimelineDrag::ClipMove { .. }
            | TimelineDrag::Scrollbar { .. } => None,
        }
    }

    fn auto_scrolls(self, pointer_x: f32) -> bool {
        match self {
            TimelineDrag::Scrub { start_x } => (pointer_x - start_x).abs() > 1.0,
            TimelineDrag::ClipMove { start_x, moved, .. } => {
                moved || (pointer_x - start_x).abs() > 5.0
            }
            TimelineDrag::ClipTrimIn { start_x, .. }
            | TimelineDrag::ClipTrimOut { start_x, .. }
            | TimelineDrag::OverlayMove { start_x, .. }
            | TimelineDrag::OverlayTrimStart { start_x, .. }
            | TimelineDrag::OverlayTrimEnd { start_x, .. } => (pointer_x - start_x).abs() > 1.0,
            TimelineDrag::Scrollbar { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewDragKind {
    MoveBox,
    ResizeBox,
    MoveText,
    ResizeText,
}

struct PreviewDrag {
    overlay: usize,
    kind: PreviewDragKind,
    origin: editor::Overlay,
    start_pointer: egui::Pos2,
}

struct ExportDialogState {
    choice: ExportChoice,
    format: ImageFormat,
    target_bytes: Option<u64>,
    error: Option<String>,
    smallest: Option<image::SmallestOutput>,
    running: bool,
}

struct VideoExportDialogState {
    choice: video::ExportChoice,
    format: VideoFormat,
    target_bytes: Option<u64>,
    error: Option<String>,
    overshoot: Option<video::OvershootOutput>,
    bitrate_budget_bytes: Option<u64>,
    running: bool,
    progress: Option<video::ExportProgress>,
    cancelling: bool,
}

impl VideoExportDialogState {
    fn clear_result(&mut self) {
        if let Some(overshoot) = self.overshoot.take() {
            let _ = std::fs::remove_file(overshoot.output);
        }
        self.error = None;
        self.bitrate_budget_bytes = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogAction {
    None,
    Cancel,
    Export,
    SaveSmallest,
    AcceptOvershoot,
    TryAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeUnit {
    Kilobytes,
    Megabytes,
    Gigabytes,
}

impl SizeUnit {
    const ALL: [Self; 3] = [Self::Kilobytes, Self::Megabytes, Self::Gigabytes];

    fn next(self) -> Self {
        let index = Self::ALL.iter().position(|&unit| unit == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    fn auto(bytes: u64) -> Self {
        const KB: u64 = 1_000;
        const MB: u64 = KB * 1_000;
        const GB: u64 = MB * 1_000;
        if bytes >= GB {
            Self::Gigabytes
        } else if bytes >= MB {
            Self::Megabytes
        } else {
            Self::Kilobytes
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Kilobytes => "KB",
            Self::Megabytes => "MB",
            Self::Gigabytes => "GB",
        }
    }

    const fn multiplier(self) -> f64 {
        match self {
            Self::Kilobytes => 1_000.0,
            Self::Megabytes => 1_000_000.0,
            Self::Gigabytes => 1_000_000_000.0,
        }
    }
}

impl LazyMediaApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_fonts(&cc.egui_ctx);

        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
            style.spacing.button_padding = Vec2::new(10.0, 5.0);
            style.spacing.scroll = egui::style::ScrollStyle::solid();
            style.spacing.scroll.bar_width = 8.0;

            let dark = style.visuals.dark_mode;
            style.visuals.panel_fill = page_bg(dark);
            style.visuals.window_fill = card_bg(dark);
            style.visuals.extreme_bg_color = page_bg(dark);
            style.visuals.faint_bg_color = card_bg(dark);
            style.visuals.text_edit_bg_color = Some(card_bg(dark));
            style.visuals.window_stroke = Stroke::new(1.0, border(dark));
            style.visuals.window_corner_radius = CornerRadius::ZERO;
            style.visuals.menu_corner_radius = CornerRadius::ZERO;
            style.visuals.window_shadow = egui::Shadow::NONE;
            style.visuals.popup_shadow = egui::Shadow::NONE;
            style.visuals.hyperlink_color = accent_text(dark);
            style.visuals.selection.bg_fill = accent_soft(dark);
            style.visuals.selection.stroke = Stroke::new(1.0, accent_text(dark));
            style.visuals.interact_cursor = Some(CursorIcon::PointingHand);

            let widgets = &mut style.visuals.widgets;
            widgets.noninteractive.corner_radius = CornerRadius::ZERO;
            widgets.noninteractive.bg_stroke = Stroke::new(1.0, border(dark));
            widgets.noninteractive.fg_stroke = Stroke::new(1.0, text_primary(dark));
            widgets.inactive.corner_radius = CornerRadius::ZERO;
            widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            widgets.inactive.bg_fill = card_bg(dark);
            widgets.inactive.bg_stroke = Stroke::new(1.0, border(dark));
            widgets.inactive.fg_stroke = Stroke::new(1.0, text_primary(dark));
            widgets.hovered.corner_radius = CornerRadius::ZERO;
            widgets.hovered.weak_bg_fill = button_hover_fill(dark);
            widgets.hovered.bg_fill = button_hover_fill(dark);
            widgets.hovered.bg_stroke = Stroke::new(1.0, accent_border(dark));
            widgets.hovered.fg_stroke = Stroke::new(1.0, text_primary(dark));
            widgets.active.corner_radius = CornerRadius::ZERO;
            widgets.active.weak_bg_fill = button_active_fill(dark);
            widgets.active.bg_fill = button_active_fill(dark);
            widgets.active.bg_stroke = Stroke::new(1.0, accent_fill(dark));
            widgets.active.fg_stroke = Stroke::new(1.0, text_primary(dark));
            widgets.open.corner_radius = CornerRadius::ZERO;
            widgets.open.weak_bg_fill = card_bg(dark);
            widgets.open.bg_fill = card_bg(dark);
            widgets.open.bg_stroke = Stroke::new(1.0, border_strong(dark));
            widgets.open.fg_stroke = Stroke::new(1.0, text_primary(dark));
        });

        // winit does not report Linux colour-scheme changes, so track the
        // XDG desktop portal ourselves and drive egui's effective theme.
        let initial_system_theme = query_system_theme().or_else(|| cc.egui_ctx.system_theme());
        let system_theme = Arc::new(Mutex::new(initial_system_theme));
        let theme = load_theme();
        let applied_theme = match theme {
            egui::ThemePreference::Dark => egui::Theme::Dark,
            egui::ThemePreference::Light => egui::Theme::Light,
            egui::ThemePreference::System => initial_system_theme.unwrap_or(egui::Theme::Dark),
        };
        cc.egui_ctx.set_theme(theme_preference(applied_theme));
        spawn_system_theme_watcher(cc.egui_ctx.clone(), Arc::clone(&system_theme));

        let mut app = Self {
            section: Section::Home,
            theme,
            applied_theme,
            system_theme,
            ffmpeg: FfmpegStatus::detect(),
            image: ImageState::new(),
            video: VideoState::new(),
            editor: EditorState::new(),
            last_save_dir: load_last_save_dir(),
            runtime_recheck: None,
            update: UpdateState::new(),
        };
        app.start_update_check(&cc.egui_ctx);
        app
    }

    fn start_update_check(&mut self, ctx: &egui::Context) {
        if self.update.receiver.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.update.receiver = Some(receiver);
        self.update.phase = UpdatePhase::Checking;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = update::check_for_update().map(UpdateEvent::Checked);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn start_update_download(&mut self, ctx: &egui::Context, release: update::ReleaseInfo) {
        if self.update.receiver.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.update.receiver = Some(receiver);
        self.update.phase = UpdatePhase::Downloading(release.clone());
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = update::download_and_install(&release).map(UpdateEvent::Downloaded);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn poll_update(&mut self, ctx: &egui::Context) {
        if let UpdatePhase::Offline { until, .. } = &self.update.phase {
            let now = Instant::now();
            if now >= *until {
                self.update.phase = UpdatePhase::Idle;
            } else {
                ctx.request_repaint_after(*until - now);
                return;
            }
        }
        let Some(receiver) = &self.update.receiver else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                None
            }
            Err(TryRecvError::Disconnected) => Some(Err(update::UpdateError::Failed(
                "The update worker stopped unexpectedly.".to_owned(),
            ))),
        };
        let Some(result) = result else {
            return;
        };
        self.update.receiver = None;
        match result {
            Ok(UpdateEvent::Checked(Some(release))) => {
                self.update.phase = UpdatePhase::Available(release);
            }
            Ok(UpdateEvent::Checked(None)) => {
                self.update.phase = UpdatePhase::UpToDate;
            }
            Ok(UpdateEvent::Downloaded(path)) => match update::launch_updated(&path) {
                Ok(()) => {
                    self.update.phase = UpdatePhase::Idle;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(error) => {
                    self.update.phase = UpdatePhase::Failed {
                        message: error.message().to_owned(),
                        retry: UpdateRetry::Check,
                    };
                }
            },
            Err(error) => {
                if error.is_offline() {
                    self.update.phase = UpdatePhase::Offline {
                        until: Instant::now() + OFFLINE_FEEDBACK,
                        message: error.message().to_owned(),
                    };
                } else {
                    let retry = match &self.update.phase {
                        UpdatePhase::Downloading(release) => UpdateRetry::Download(release.clone()),
                        _ => UpdateRetry::Check,
                    };
                    self.update.phase = UpdatePhase::Failed {
                        message: error.message().to_owned(),
                        retry,
                    };
                }
            }
        }
        ctx.request_repaint();
    }

    fn update_button(&mut self, ui: &mut egui::Ui, dark: bool) {
        if let UpdatePhase::Offline { message, .. } = &self.update.phase {
            let response = egui::Frame::new()
                .fill(offline_soft(dark))
                .stroke(Stroke::new(1.0, offline_border(dark)))
                .corner_radius(CornerRadius::ZERO)
                .inner_margin(Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new("offline").size(9.5).color(offline_text(dark)));
                })
                .response;
            response.on_hover_text(message);
            return;
        }
        let (label, tooltip, enabled, highlight) = match &self.update.phase {
            UpdatePhase::Idle => (
                "check for updates",
                "Check GitHub Releases for a newer version".to_owned(),
                true,
                false,
            ),
            UpdatePhase::Checking => (
                "checking",
                "Checking GitHub Releases...".to_owned(),
                false,
                false,
            ),
            UpdatePhase::UpToDate => (
                "check for updates",
                format!(
                    "You are running the latest version (v{APP_VERSION}). Click to check again."
                ),
                true,
                false,
            ),
            UpdatePhase::Available(release) => (
                "update",
                format!(
                    "Update {} is available. Click to download, install and restart.",
                    release.tag
                ),
                true,
                true,
            ),
            UpdatePhase::Downloading(release) => (
                "downloading",
                format!("Downloading and verifying {}...", release.tag),
                false,
                true,
            ),
            UpdatePhase::Failed { message, .. } => {
                ("retry", format!("{message}\nClick to retry."), true, false)
            }
            UpdatePhase::Offline { message, .. } => ("offline", message.clone(), false, false),
        };
        let color = if highlight {
            accent_text(dark)
        } else if enabled {
            muted_text(dark)
        } else {
            faint_text(dark)
        };
        let response = styled_button(
            ui,
            RichText::new(label).size(10.0).color(color),
            enabled,
            Vec2::new(0.0, 18.0),
            ButtonPalette {
                idle_fill: if highlight {
                    accent_soft(dark)
                } else {
                    Color32::TRANSPARENT
                },
                idle_stroke: Stroke::new(
                    1.0,
                    if highlight {
                        accent_border(dark)
                    } else {
                        border(dark)
                    },
                ),
                hover_fill: button_hover_fill(dark),
                hover_stroke: Stroke::new(1.0, accent_border(dark)),
                active_fill: button_active_fill(dark),
                active_stroke: Stroke::new(1.0, accent_fill(dark)),
            },
        );
        let response = if enabled {
            response.on_hover_text(tooltip)
        } else {
            response.on_disabled_hover_text(tooltip)
        };
        if response.clicked() {
            match &self.update.phase {
                UpdatePhase::Idle | UpdatePhase::UpToDate => {
                    self.start_update_check(ui.ctx());
                }
                UpdatePhase::Available(release) => {
                    let release = release.clone();
                    self.start_update_download(ui.ctx(), release);
                }
                UpdatePhase::Failed { retry, .. } => match retry.clone() {
                    UpdateRetry::Check => self.start_update_check(ui.ctx()),
                    UpdateRetry::Download(release) => {
                        self.start_update_download(ui.ctx(), release);
                    }
                },
                UpdatePhase::Checking
                | UpdatePhase::Downloading(_)
                | UpdatePhase::Offline { .. } => {}
            }
        }
    }

    fn desired_theme(&self) -> egui::Theme {
        match self.theme {
            egui::ThemePreference::Dark => egui::Theme::Dark,
            egui::ThemePreference::Light => egui::Theme::Light,
            egui::ThemePreference::System => self
                .system_theme
                .lock()
                .ok()
                .and_then(|theme| *theme)
                .unwrap_or(egui::Theme::Dark),
        }
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        let desired = self.desired_theme();
        if desired != self.applied_theme {
            self.applied_theme = desired;
            ctx.set_theme(theme_preference(desired));
            ctx.request_repaint();
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(212.0)
            .show_separator_line(true)
            .frame(
                Frame::new()
                    .fill(sidebar_bg(dark))
                    .inner_margin(Margin::symmetric(14, 14)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    brand_mark(ui, dark);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(tools::APP_NAME)
                            .size(12.5)
                            .color(text_primary(dark)),
                    );
                });
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(
                        RichText::new(format!("v{APP_VERSION}"))
                            .size(10.0)
                            .color(muted_text(dark)),
                    );
                    if matches!(self.update.phase, UpdatePhase::UpToDate) {
                        ui.label(RichText::new("latest").size(10.0).color(accent_text(dark)));
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().button_padding = Vec2::new(6.0, 2.0);
                    self.update_button(ui, dark);
                });
                ui.add_space(18.0);

                ui.label(
                    RichText::new("// navigate")
                        .size(10.5)
                        .color(faint_text(dark)),
                );
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                for section in Section::ALL {
                    if nav_item(ui, section, self.section == section, dark) {
                        self.section = section;
                    }
                }

                // Footer, pinned to the bottom (first item added ends up lowest).
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    let theme_button = egui::Button::new(
                        RichText::new(format!("theme: {}", theme_name(self.theme).to_lowercase()))
                            .size(11.5),
                    )
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(ui.available_width(), 28.0));
                    if ui
                        .add(theme_button)
                        .on_hover_text("Click to cycle between System, Dark and Light themes")
                        .clicked()
                    {
                        self.theme = next_theme(self.theme);
                        let _ = persist_theme(self.theme);
                        self.sync_theme(ui.ctx());
                    }
                    hline(ui, border(dark));
                });
            });
    }

    fn home_page(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        ui.label(
            RichText::new("// local media toolbox")
                .size(10.5)
                .color(muted_text(dark)),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.label(RichText::new("$").size(25.0).color(accent_text(dark)));
            ui.label(
                RichText::new("What are we working on?")
                    .size(25.0)
                    .color(text_primary(dark)),
            );
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "A local-first toolbox for images, videos and small edits. Every job runs through \
                 the ffmpeg already installed on your machine — nothing is uploaded and there are \
                 no accounts.",
            )
            .size(12.5)
            .color(muted_text(dark)),
        );
        ui.add_space(18.0);

        let mut navigate_to = None;
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.columns(3, |cols| {
            let sections = [Section::Image, Section::Video, Section::Editor];
            for (col, section) in cols.iter_mut().zip(sections) {
                if let Some(page) = section.tool_page()
                    && section_card(col, page, dark)
                {
                    navigate_to = Some(section);
                }
            }
        });
        if let Some(section) = navigate_to {
            self.section = section;
        }

        ui.add_space(22.0);
        runtime_section(ui, &mut self.ffmpeg, &mut self.runtime_recheck, dark);
    }

    fn poll_image_job(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.image.job else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(outcome)) => {
                let parent = outcome
                    .output
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .or_else(|| std::env::current_dir().ok());
                if let Some(parent) = parent {
                    let _ = persist_last_save_dir(&parent);
                    self.last_save_dir = Some(parent);
                }
                self.image.job = None;
                self.image.dialog = None;
                self.image.last_export = Some(outcome);
            }
            Ok(Err(failure)) => {
                self.image.job = None;
                if let Some(dialog) = &mut self.image.dialog {
                    dialog.running = false;
                    dialog.error = Some(failure.message);
                    dialog.smallest = failure.smallest;
                }
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(TryRecvError::Disconnected) => {
                self.image.job = None;
                if let Some(dialog) = &mut self.image.dialog {
                    dialog.running = false;
                    dialog.error = Some("The export worker stopped unexpectedly.".to_owned());
                }
            }
        }
    }

    fn poll_video_job(&mut self, ctx: &egui::Context) {
        loop {
            let message = match self.video.job.as_ref() {
                Some(receiver) => match receiver.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.video.job = None;
                        self.video.cancel = None;
                        if let Some(dialog) = &mut self.video.dialog {
                            dialog.running = false;
                            dialog.cancelling = false;
                            dialog.progress = None;
                            dialog.error =
                                Some("The export worker stopped unexpectedly.".to_owned());
                        }
                        return;
                    }
                },
                None => return,
            };
            match message {
                VideoJobMessage::Progress(progress) => {
                    if let Some(dialog) = &mut self.video.dialog {
                        dialog.progress = Some(progress);
                    }
                    ctx.request_repaint();
                }
                VideoJobMessage::Finished(Ok(outcome)) => {
                    let parent = outcome
                        .output
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(Path::to_path_buf)
                        .or_else(|| std::env::current_dir().ok());
                    if let Some(parent) = parent {
                        let _ = persist_last_save_dir(&parent);
                        self.last_save_dir = Some(parent);
                    }
                    self.video.job = None;
                    self.video.cancel = None;
                    self.video.dialog = None;
                    self.video.last_export = Some(outcome);
                    return;
                }
                VideoJobMessage::Finished(Err(failure)) => {
                    self.video.job = None;
                    self.video.cancel = None;
                    if let Some(dialog) = &mut self.video.dialog {
                        dialog.running = false;
                        dialog.cancelling = false;
                        dialog.progress = None;
                        dialog.error = Some(failure.message);
                        dialog.overshoot = failure.overshoot;
                    }
                    return;
                }
                VideoJobMessage::Cancelled => {
                    self.video.job = None;
                    self.video.cancel = None;
                    self.video.dialog = None;
                    return;
                }
            }
        }
    }

    fn load_image(&mut self, path: PathBuf) {
        match image::probe_image(&path) {
            Ok(info) => {
                self.image.target.load(info.size_bytes);
                self.image.import_error = None;
                self.image.last_export = None;
                self.image.dialog = None;
                self.image.info = Some(info);
            }
            Err(error) => {
                self.image.import_error = Some(error);
            }
        }
    }

    fn choose_image(&mut self) {
        match pick_image_file(self.last_save_dir.as_deref()) {
            Ok(Some(path)) => self.load_image(path),
            Ok(None) => {}
            Err(error) => self.image.import_error = Some(error),
        }
    }

    fn load_video(&mut self, path: PathBuf) {
        match video::probe_video(&path) {
            Ok(info) => {
                self.video.target.load(info.size_bytes);
                self.video.import_error = None;
                self.video.last_export = None;
                self.video.dialog = None;
                self.video.info = Some(info);
            }
            Err(error) => {
                self.video.import_error = Some(error);
            }
        }
    }

    fn choose_video(&mut self) {
        match pick_video_file(self.last_save_dir.as_deref()) {
            Ok(Some(path)) => self.load_video(path),
            Ok(None) => {}
            Err(error) => self.video.import_error = Some(error),
        }
    }

    fn poll_editor_render_job(&mut self, ctx: &egui::Context) {
        loop {
            let message = match &self.editor.render_job {
                Some(job) => match job.receiver.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => {
                        let key = self.editor.render_job.take().map(|job| job.key);
                        self.editor.render_cancel = None;
                        self.editor.render_progress = None;
                        self.editor.render_cancelling = false;
                        if let Some(key) = key {
                            self.editor.render_error = Some((
                                key,
                                "The preview render worker stopped unexpectedly.".to_owned(),
                            ));
                        }
                        return;
                    }
                },
                None => return,
            };
            match message {
                RenderJobMessage::Progress(fraction) => {
                    self.editor.render_progress = Some(fraction);
                    ctx.request_repaint();
                }
                RenderJobMessage::Finished { key, result } => {
                    self.editor.render_job = None;
                    self.editor.render_cancel = None;
                    self.editor.render_progress = None;
                    self.editor.render_cancelling = false;
                    match result {
                        Ok(path) => {
                            self.editor.render_cache.insert(key, path);
                            self.editor.render_error = None;
                        }
                        Err(editor::ExportStop::Failed(message)) => {
                            self.editor.render_error = Some((key, message));
                        }
                        Err(editor::ExportStop::Cancelled) => {}
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn poll_editor_jobs(&mut self, ctx: &egui::Context) {
        self.poll_editor_render_job(ctx);
        self.update_editor_playback(ctx);
        let preview_message = match &self.editor.preview_job {
            Some(job) => match job.receiver.try_recv() {
                Ok(result) => Some((job.key.clone(), result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some((
                    job.key.clone(),
                    Err("The preview worker stopped unexpectedly.".to_owned()),
                )),
            },
            None => None,
        };
        if let Some((key, result)) = preview_message {
            self.editor.preview_job = None;
            match result {
                Ok(frame) => {
                    self.upload_preview_rgba(ctx, frame.width, frame.height, &frame.rgba);
                    self.editor.preview_texture_key = Some(key);
                    self.editor.preview_error = None;
                }
                Err(error) => self.editor.preview_error = Some(error),
            }
            ctx.request_repaint();
        } else if self.editor.preview_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }

        loop {
            let message = match self.editor.export_job.as_ref() {
                Some(receiver) => match receiver.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.editor.export_job = None;
                        self.editor.export_cancel = None;
                        self.editor.export_running = false;
                        self.editor.export_cancelling = false;
                        self.editor.export_progress = None;
                        self.editor.export_error =
                            Some("The export worker stopped unexpectedly.".to_owned());
                        return;
                    }
                },
                None => return,
            };
            match message {
                EditorJobMessage::Progress(fraction) => {
                    self.editor.export_progress = Some(fraction);
                    ctx.request_repaint();
                }
                EditorJobMessage::Finished(result) => {
                    if let Ok(outcome) = &result {
                        let parent = outcome
                            .output
                            .parent()
                            .filter(|parent| !parent.as_os_str().is_empty())
                            .map(Path::to_path_buf)
                            .or_else(|| std::env::current_dir().ok());
                        if let Some(parent) = parent {
                            let _ = persist_last_save_dir(&parent);
                            self.last_save_dir = Some(parent);
                        }
                    }
                    self.editor.export_job = None;
                    self.editor.export_cancel = None;
                    self.editor.export_running = false;
                    self.editor.export_cancelling = false;
                    self.editor.export_progress = None;
                    match result {
                        Ok(outcome) => {
                            self.editor.export_error = None;
                            self.editor.last_export = Some(outcome);
                        }
                        Err(editor::ExportStop::Failed(message)) => {
                            self.editor.export_error = Some(message);
                        }
                        Err(editor::ExportStop::Cancelled) => {
                            self.editor.export_error = None;
                        }
                    }
                    return;
                }
            }
        }
    }

    fn upload_preview_rgba(&mut self, ctx: &egui::Context, width: u32, height: u32, rgba: &[u8]) {
        let image =
            egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], rgba);
        self.editor.preview_generation = self.editor.preview_generation.wrapping_add(1);
        let texture = ctx.load_texture(
            format!("editor-preview-{}", self.editor.preview_generation),
            image,
            egui::TextureOptions::LINEAR,
        );
        self.editor.preview_texture = Some(texture);
    }

    fn start_editor_playback(&mut self, ctx: &egui::Context) {
        if self.editor.clips.is_empty() {
            return;
        }
        self.stop_editor_playback();
        let total = editor::project_duration(&self.editor.clips);
        if total <= 0.0 {
            return;
        }
        if self.editor.playhead >= total - 0.02 {
            self.editor.playhead = 0.0;
        }
        let start = self.editor.playhead.clamp(0.0, total);
        let (project_w, project_h) = editor::project_dimensions(&self.editor.clips);
        let stream = match editor::spawn_video_playback_cached(
            &self.editor.clips,
            start,
            project_w,
            project_h,
            &self.editor.render_cache,
        ) {
            Ok(stream) => stream,
            Err(error) => {
                self.editor.preview_error = Some(error);
                return;
            }
        };
        let pending_audio = match editor::prepare_audio_playback(&self.editor.clips, start) {
            Ok(audio) => audio,
            Err(error) => {
                self.editor.preview_error = Some(error);
                None
            }
        };
        let width = stream.width;
        let height = stream.height;
        let fps = stream.fps;
        let video_child = stream.child;
        let mut stdout = stream.stdout;
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(4);
        let repaint_ctx = ctx.clone();
        let frame_len = width as usize * height as usize * 4;
        std::thread::spawn(move || {
            use std::io::Read;
            loop {
                if thread_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let mut buffer = vec![0u8; frame_len];
                if stdout.read_exact(&mut buffer).is_err() {
                    break;
                }
                if sender.send(buffer).is_err() {
                    break;
                }
                repaint_ctx.request_repaint();
            }
        });
        self.editor.preview_job = None;
        self.editor.playback = Some(PlaybackJob {
            receiver,
            cancel,
            video_child,
            pending_audio,
            audio: None,
            started_at: None,
            start_time: start,
            fps,
            width,
            height,
            next_frame: 0,
        });
        self.editor.playing = true;
        self.editor.preview_texture_key = None;
        self.editor.preview_error = None;
        ctx.request_repaint();
    }

    fn stop_editor_playback(&mut self) {
        self.editor.playing = false;
        let Some(job) = self.editor.playback.take() else {
            return;
        };
        job.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut child) = job.video_child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(pending) = job.pending_audio {
            pending.kill();
        }
        if let Some(audio) = job.audio {
            audio.kill();
        }
    }

    fn update_editor_playback(&mut self, ctx: &egui::Context) {
        if !self.editor.playing {
            return;
        }
        let total = editor::project_duration(&self.editor.clips);
        let repaint_ms = if editor::project_fps(&self.editor.clips) > 60 {
            4
        } else {
            8
        };
        let needs_preroll = match self.editor.playback.as_ref() {
            Some(job) => job.started_at.is_none(),
            None => {
                self.editor.playing = false;
                return;
            }
        };
        if needs_preroll {
            let first = {
                let Some(job) = self.editor.playback.as_mut() else {
                    return;
                };
                match job.receiver.try_recv() {
                    Ok(frame) => Ok((frame, job.width, job.height, job.start_time)),
                    Err(TryRecvError::Empty) => Err(false),
                    Err(TryRecvError::Disconnected) => Err(true),
                }
            };
            let (frame, width, height, start_time) = match first {
                Ok(first) => first,
                Err(disconnected) => {
                    if disconnected {
                        self.stop_editor_playback();
                        self.editor.preview_texture_key = None;
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(4));
                    }
                    return;
                }
            };
            let pending_audio = self
                .editor
                .playback
                .as_mut()
                .and_then(|job| job.pending_audio.take());
            let mut audio_error = None;
            let audio = match pending_audio {
                Some(pending) => match pending.start() {
                    Ok(audio) => Some(audio),
                    Err(error) => {
                        audio_error = Some(error);
                        None
                    }
                },
                None => None,
            };
            if frame.len() == width as usize * height as usize * 4 {
                self.upload_preview_rgba(ctx, width, height, &frame);
                self.editor.preview_texture_key = None;
            }
            if let Some(job) = self.editor.playback.as_mut() {
                job.audio = audio;
                job.started_at = Some(Instant::now());
                job.next_frame = 1;
            }
            if let Some(error) = audio_error {
                self.editor.preview_error = Some(error);
            }
            self.editor.playhead = start_time.clamp(0.0, total);
            ctx.request_repaint_after(Duration::from_millis(repaint_ms));
            return;
        }
        let (frame, width, height, current, finished, disconnected) = {
            let Some(job) = self.editor.playback.as_mut() else {
                self.editor.playing = false;
                return;
            };
            let Some(started_at) = job.started_at else {
                return;
            };
            let elapsed = started_at.elapsed().as_secs_f64();
            let current = job.start_time + elapsed;
            let finished = current >= total;
            let fps = f64::from(job.fps);
            let target = (elapsed * fps).floor() as usize;
            let mut new_frame = None;
            let mut disconnected = false;
            loop {
                if job.next_frame >= target {
                    break;
                }
                match job.receiver.try_recv() {
                    Ok(_) => job.next_frame += 1,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if !finished && !disconnected && elapsed * fps >= job.next_frame as f64 {
                match job.receiver.try_recv() {
                    Ok(frame) => {
                        job.next_frame += 1;
                        new_frame = Some(frame);
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => disconnected = true,
                }
            }
            (
                new_frame,
                job.width,
                job.height,
                current,
                finished,
                disconnected,
            )
        };
        if finished {
            self.editor.playhead = total;
            self.stop_editor_playback();
            self.editor.preview_texture_key = None;
            ctx.request_repaint();
            return;
        }
        if let Some(frame) = frame
            && frame.len() == width as usize * height as usize * 4
        {
            self.upload_preview_rgba(ctx, width, height, &frame);
            self.editor.preview_texture_key = None;
        }
        self.editor.playhead = current.clamp(0.0, total);
        if disconnected {
            self.stop_editor_playback();
            self.editor.preview_texture_key = None;
            ctx.request_repaint();
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
    }

    fn apply_editor_history(&mut self, redo: bool) {
        self.stop_editor_playback();
        let changed = if redo {
            self.editor.redo()
        } else {
            self.editor.undo()
        };
        if !changed {
            return;
        }
        self.editor.import_error = None;
        self.editor.preview_texture = None;
        self.editor.preview_texture_key = None;
        self.editor.preview_job = None;
        self.editor.preview_generation = self.editor.preview_generation.wrapping_add(1);
        let total = editor::project_duration(&self.editor.clips);
        self.editor.playhead = self.editor.playhead.clamp(0.0, total);
        editor::clamp_overlays(&mut self.editor.overlays, total);
        self.sanitize_editor_state();
    }

    fn undo_editor_change(&mut self) {
        self.apply_editor_history(false);
    }

    fn redo_editor_change(&mut self) {
        self.apply_editor_history(true);
    }

    fn cut_editor_clip(&mut self) {
        if self.editor.clips.is_empty() {
            return;
        }
        self.stop_editor_playback();
        let total = editor::project_duration(&self.editor.clips);
        let time = self.editor.playhead.clamp(0.0, total);
        let Some((clip_index, _)) = active_clip_at(&self.editor.clips, time) else {
            return;
        };
        if !editor::can_cut_clip(&self.editor.clips, clip_index, time) {
            return;
        }
        self.editor.record_undo_before_change();
        if let Some(right_index) = editor::split_clip_at(&mut self.editor.clips, time) {
            self.editor.selected_clip = Some(right_index);
            self.editor.selected_overlay = None;
            self.editor.last_export = None;
            let new_total = editor::project_duration(&self.editor.clips);
            editor::clamp_overlays(&mut self.editor.overlays, new_total);
        }
    }

    fn reorder_editor_clip(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        self.editor.record_undo_before_change();
        editor::move_clip(&mut self.editor.clips, from, to);
        self.editor.last_export = None;
    }

    fn duplicate_editor_clip(&mut self, index: usize) {
        if index >= self.editor.clips.len() {
            return;
        }
        self.stop_editor_playback();
        self.editor.record_undo_before_change();
        if let Some(new_index) = editor::duplicate_clip_left(&mut self.editor.clips, index) {
            self.editor.selected_clip = Some(new_index);
            self.editor.selected_overlay = None;
            self.editor.last_export = None;
            let total = editor::project_duration(&self.editor.clips);
            self.editor.playhead = self.editor.playhead.clamp(0.0, total);
            editor::clamp_overlays(&mut self.editor.overlays, total);
        }
    }

    fn move_editor_overlay(&mut self, index: usize, up: bool) {
        if index >= self.editor.overlays.len() {
            return;
        }
        let target = if up {
            index + 1
        } else {
            match index.checked_sub(1) {
                Some(target) => target,
                None => return,
            }
        };
        if target >= self.editor.overlays.len() {
            return;
        }
        self.stop_editor_playback();
        self.editor.record_undo_before_change();
        self.editor.overlays.swap(index, target);
        self.editor.selected_overlay = Some(target);
        self.editor.context_target = None;
        self.editor.last_export = None;
    }

    fn step_editor_playhead(&mut self, delta_seconds: f64) {
        let total = editor::project_duration(&self.editor.clips);
        if total <= 0.0 {
            return;
        }
        self.stop_editor_playback();
        self.editor.playhead = (self.editor.playhead + delta_seconds).clamp(0.0, total);
        self.editor.preview_scrubbing = false;
        self.editor.preview_last_scrub = Some(Instant::now());
    }

    fn toggle_editor_playback(&mut self, ctx: &egui::Context) {
        if self.editor.playing {
            self.stop_editor_playback();
            self.editor.preview_texture_key = None;
        } else {
            self.start_editor_playback(ctx);
        }
    }

    fn begin_editor_render(&mut self, ctx: &egui::Context) {
        if self.editor.render_job.is_some() {
            return;
        }
        let Some(index) = self.editor.selected_clip else {
            return;
        };
        let Some(clip) = self.editor.clips.get(index).cloned() else {
            return;
        };
        if !clip.smooth_motion {
            return;
        }
        let key = editor::render_cache_key(&clip, &self.editor.clips);
        if self
            .editor
            .render_cache
            .get(&key)
            .is_some_and(|path| path.is_file())
        {
            return;
        }
        if self.editor.render_dir.is_none() {
            match editor::create_render_cache_dir() {
                Ok(dir) => self.editor.render_dir = Some(dir),
                Err(message) => {
                    self.editor.render_error = Some((key, message));
                    return;
                }
            }
        }
        let Some(dir) = self.editor.render_dir.clone() else {
            return;
        };
        if !dir.is_dir()
            && let Err(err) = std::fs::create_dir_all(&dir)
        {
            self.editor.render_error = Some((
                key,
                format!("Could not recreate the preview cache folder: {err}"),
            ));
            return;
        }
        let output = dir.join(key.file_name());
        let (project_w, project_h) = editor::project_dimensions(&self.editor.clips);
        let (width, height) = editor::preview_dimensions(project_w, project_h);
        let project_fps = editor::project_fps(&self.editor.clips);
        self.stop_editor_playback();
        self.editor.render_error = None;
        self.editor.render_progress = Some(0.0);
        self.editor.render_cancelling = false;
        let cancel = Arc::new(AtomicBool::new(false));
        self.editor.render_cancel = Some(Arc::clone(&cancel));
        let (sender, receiver) = mpsc::channel();
        self.editor.render_job = Some(RenderJob {
            key: key.clone(),
            receiver,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let result = editor::render_clip_cache(
                &clip,
                project_fps,
                width,
                height,
                &output,
                &cancel,
                &mut |fraction| {
                    let _ = progress_sender.send(RenderJobMessage::Progress(fraction));
                },
            )
            .map(|()| output);
            let _ = sender.send(RenderJobMessage::Finished { key, result });
            ctx.request_repaint();
        });
    }

    fn cancel_editor_render(&mut self) {
        if let Some(cancel) = &self.editor.render_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.editor.render_cancelling = true;
        }
    }

    fn remove_selected_editor_item(&mut self) {
        if let Some(index) = self.editor.selected_overlay {
            self.remove_editor_overlay(index);
        } else if let Some(index) = self.editor.selected_clip {
            self.remove_editor_clip(index);
        }
    }

    fn remove_editor_clip(&mut self, index: usize) {
        if index >= self.editor.clips.len() {
            return;
        }
        self.stop_editor_playback();
        self.editor.record_undo_before_change();
        self.editor.clips.remove(index);
        self.editor.selected_clip = if self.editor.clips.is_empty() {
            None
        } else {
            Some(index.min(self.editor.clips.len() - 1))
        };
        let new_total = editor::project_duration(&self.editor.clips);
        self.editor.playhead = self.editor.playhead.clamp(0.0, new_total);
        if self.editor.clips.is_empty() {
            self.editor.overlays.clear();
            self.editor.selected_overlay = None;
            self.editor.preview_texture = None;
            self.editor.preview_texture_key = None;
            self.editor.preview_job = None;
            self.editor.context_target = None;
        } else {
            editor::clamp_overlays(&mut self.editor.overlays, new_total);
        }
        self.editor.last_export = None;
    }

    fn remove_editor_overlay(&mut self, index: usize) {
        if index >= self.editor.overlays.len() {
            return;
        }
        self.stop_editor_playback();
        self.editor.record_undo_before_change();
        self.editor.overlays.remove(index);
        self.editor.selected_overlay = None;
        self.editor.selected_clip = None;
        self.editor.context_target = None;
        self.editor.last_export = None;
    }

    fn zoom_editor_timeline(&mut self, factor: f32) {
        let total = editor::project_duration(&self.editor.clips);
        if total <= 0.0 {
            return;
        }
        let view = self.editor.timeline_view_width.max(1.0);
        let fit_pps = view / total as f32;
        let old_pps = self.editor.timeline_pps.max(fit_pps).max(1.0);
        let new_pps = (old_pps * factor).clamp(fit_pps, 600.0);
        let center_time = (self.editor.timeline_scroll + view * 0.5) / old_pps;
        let (_, max_scroll) = timeline_scroll_limits(total, new_pps, view);
        self.editor.timeline_scroll = (center_time * new_pps - view * 0.5).clamp(0.0, max_scroll);
        self.editor.timeline_pps = if new_pps <= fit_pps + 0.01 {
            0.0
        } else {
            new_pps
        };
    }

    fn fit_editor_timeline(&mut self) {
        self.editor.timeline_pps = 0.0;
        self.editor.timeline_scroll = 0.0;
    }

    fn add_editor_clips(&mut self, paths: Vec<PathBuf>) {
        self.stop_editor_playback();
        let mut errors = Vec::new();
        let mut infos = Vec::new();
        for path in paths {
            match video::probe_video(&path) {
                Ok(info) => infos.push(info),
                Err(error) => errors.push(error),
            }
        }
        if !infos.is_empty() {
            self.editor.record_undo_before_change();
            for info in infos {
                self.editor.clips.push(editor::Clip::new(info));
            }
            if self.editor.selected_clip.is_none() {
                self.editor.selected_clip = Some(0);
            }
            self.editor.import_error = (!errors.is_empty()).then(|| errors.join("\n"));
            self.editor.last_export = None;
            let total = editor::project_duration(&self.editor.clips);
            self.editor.playhead = self.editor.playhead.clamp(0.0, total);
            editor::clamp_overlays(&mut self.editor.overlays, total);
        } else if !errors.is_empty() {
            self.editor.import_error = Some(errors.join("\n"));
        }
    }

    fn choose_editor_clips(&mut self) {
        match pick_video_files(self.last_save_dir.as_deref()) {
            Ok(paths) if !paths.is_empty() => self.add_editor_clips(paths),
            Ok(_) => {}
            Err(error) => self.editor.import_error = Some(error),
        }
    }

    fn add_editor_overlay(&mut self, text: bool) {
        self.stop_editor_playback();
        let total = editor::project_duration(&self.editor.clips);
        if total <= 0.0 {
            return;
        }
        let min_duration = editor::MIN_OVERLAY_DURATION.min(total);
        let duration = editor::DEFAULT_OVERLAY_DURATION
            .min(total)
            .max(min_duration);
        let start = self.editor.playhead.clamp(0.0, (total - duration).max(0.0));
        let overlay = if text {
            editor::Overlay::new_text(start, duration)
        } else {
            editor::Overlay::new_box(start, duration)
        };
        self.editor.record_undo_before_change();
        self.editor.overlays.push(overlay);
        self.editor.selected_overlay = Some(self.editor.overlays.len() - 1);
        self.editor.selected_clip = None;
        self.editor.last_export = None;
    }

    fn sanitize_editor_state(&mut self) {
        let total = editor::project_duration(&self.editor.clips);
        self.editor.playhead = self.editor.playhead.clamp(0.0, total);
        if self
            .editor
            .selected_clip
            .is_some_and(|index| index >= self.editor.clips.len())
        {
            self.editor.selected_clip = None;
        }
        if self
            .editor
            .selected_overlay
            .is_some_and(|index| index >= self.editor.overlays.len())
        {
            self.editor.selected_overlay = None;
        }
        editor::clamp_overlays(&mut self.editor.overlays, total);
        for clip in &mut self.editor.clips {
            clip.set_speed(clip.speed);
            clip.frame_multiplier = clip.frame_multiplier.clamp(1, editor::MAX_FRAME_MULTIPLIER);
            let duration = clip.duration();
            clip.volume = clip.volume.clamp(0.0, 2.0);
            clip.fade_in = clip.fade_in.clamp(0.0, duration);
            clip.fade_out = clip.fade_out.clamp(0.0, duration);
        }
    }

    fn editor_page(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        if !self.ffmpeg.is_ready() {
            warn_banner(ui, ffmpeg::INSTALL_HINT, dark);
            ui.add_space(10.0);
        }
        if let Some(error) = self.editor.import_error.clone() {
            warn_banner(ui, &error, dark);
            ui.add_space(10.0);
        }

        if !ui.ctx().egui_wants_keyboard_input() {
            let (undo_pressed, redo_pressed) = ui.input(|input| {
                let plain = (input.modifiers.ctrl || input.modifiers.command)
                    && !input.modifiers.alt
                    && !input.modifiers.shift;
                (
                    plain && input.key_pressed(egui::Key::Z),
                    plain && input.key_pressed(egui::Key::Y),
                )
            });
            if undo_pressed {
                self.undo_editor_change();
            }
            if redo_pressed {
                self.redo_editor_change();
            }
        }

        if self.editor.clips.is_empty() {
            let dragging = ui.ctx().input(|input| !input.raw.hovered_files.is_empty());
            if media_drop_zone(
                ui,
                dark,
                dragging,
                "drop video clips here",
                "mp4 · mkv · webm · mov — add one or several clips",
            ) {
                self.choose_editor_clips();
            }
            return;
        }

        self.sanitize_editor_state();

        if !ui.ctx().egui_wants_keyboard_input() {
            let (space_pressed, back_second, forward_second) = ui.input_mut(|input| {
                (
                    input.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
                )
            });
            let (cut, duplicate, remove) = ui.input(|input| {
                let plain =
                    !input.modifiers.ctrl && !input.modifiers.alt && !input.modifiers.command;
                let d = plain && input.key_pressed(egui::Key::D);
                (
                    plain && input.key_pressed(egui::Key::X),
                    d && !input.modifiers.shift,
                    d && input.modifiers.shift,
                )
            });
            if cut {
                self.cut_editor_clip();
            }
            if duplicate && let Some(index) = self.editor.selected_clip {
                self.duplicate_editor_clip(index);
            }
            if remove {
                self.remove_selected_editor_item();
            }
            if space_pressed {
                self.toggle_editor_playback(ui.ctx());
            }
            if back_second {
                self.step_editor_playhead(-1.0);
            }
            if forward_second {
                self.step_editor_playhead(1.0);
            }
        }

        let timeline_total = editor::project_duration(&self.editor.clips);
        let fit_pps = if timeline_total > 0.0 {
            self.editor.timeline_view_width.max(1.0) / timeline_total as f32
        } else {
            1.0
        };
        let effective_pps = self.editor.timeline_pps.max(fit_pps).max(1.0);
        let can_zoom_out = effective_pps > fit_pps + 0.01;
        let can_zoom_in = effective_pps < 599.0;
        let mut add_clips = false;
        let mut add_box = false;
        let mut add_text = false;
        let mut undo_clicked = false;
        let mut redo_clicked = false;
        let can_undo = self.editor.can_undo();
        let can_redo = self.editor.can_redo();
        let mut zoom_out = false;
        let mut zoom_in = false;
        let mut reset_zoom = false;
        let summary = {
            let total = editor::project_duration(&self.editor.clips);
            let (width, height) = editor::project_dimensions(&self.editor.clips);
            format!(
                "{}  ·  {}x{}  ·  {} fps  ·  {} clips",
                format_editor_time(total),
                width,
                height,
                editor::project_fps(&self.editor.clips),
                self.editor.clips.len()
            )
        };
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(summary).size(10.5).color(faint_text(dark)));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if editor_toolbar_button(ui, "add clips", dark) {
                            add_clips = true;
                        }
                        if editor_toolbar_button(ui, "+ box", dark) {
                            add_box = true;
                        }
                        if editor_toolbar_button(ui, "+ text", dark) {
                            add_text = true;
                        }
                        if editor_toolbar_button_enabled(ui, "undo", dark, can_undo)
                            .on_hover_text("Undo the last timeline change (Ctrl+Z)")
                            .clicked()
                        {
                            undo_clicked = true;
                        }
                        if editor_toolbar_button_enabled(ui, "redo", dark, can_redo)
                            .on_hover_text("Redo the last undone timeline change (Ctrl+Y)")
                            .clicked()
                        {
                            redo_clicked = true;
                        }
                        if editor_toolbar_button_enabled(ui, "zoom -", dark, can_zoom_out)
                            .on_hover_text("Zoom the timeline out")
                            .clicked()
                        {
                            zoom_out = true;
                        }
                        if editor_toolbar_button_enabled(ui, "zoom +", dark, can_zoom_in)
                            .on_hover_text("Zoom the timeline in")
                            .clicked()
                        {
                            zoom_in = true;
                        }
                        if editor_toolbar_button_enabled(ui, "reset zoom", dark, can_zoom_out)
                            .on_hover_text(
                                "Reset the timeline zoom to fit the whole timeline in view",
                            )
                            .clicked()
                        {
                            reset_zoom = true;
                        }
                    });
                });
            });
        });
        if add_clips {
            self.choose_editor_clips();
        }
        if add_box {
            self.add_editor_overlay(false);
        }
        if add_text {
            self.add_editor_overlay(true);
        }
        if undo_clicked {
            self.undo_editor_change();
        }
        if redo_clicked {
            self.redo_editor_change();
        }
        if zoom_out {
            self.zoom_editor_timeline(0.8);
        }
        if zoom_in {
            self.zoom_editor_timeline(1.25);
        }
        if reset_zoom {
            self.fit_editor_timeline();
        }
        ui.add_space(10.0);

        let available = ui.available_width();
        let gap = 12.0;
        let preview_width = ((available - gap) * 0.62).clamp(320.0, 760.0);
        let inspector_width = (available - preview_width - gap).max(230.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                Vec2::new(preview_width, 10.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(preview_width);
                    self.editor_preview(ui, dark);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(inspector_width, 10.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(inspector_width);
                    self.editor_inspector(ui, dark);
                },
            );
        });
        ui.add_space(10.0);

        let cut_enabled =
            active_clip_at(&self.editor.clips, self.editor.playhead).is_some_and(|(index, _)| {
                editor::can_cut_clip(&self.editor.clips, index, self.editor.playhead)
            });
        let remove_enabled =
            self.editor.selected_clip.is_some() || self.editor.selected_overlay.is_some();
        let duplicate_enabled = self.editor.selected_clip.is_some();
        let playing = self.editor.playing;
        let mut toggle_play = false;
        let mut step_frame = 0_i32;
        let mut cut_clicked = false;
        let mut duplicate_clicked = false;
        let mut remove_clicked = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let play_label = if playing { "pause" } else { "play" };
            if primary_button(
                ui,
                RichText::new(play_label).size(11.0).color(on_accent(dark)),
                dark,
                true,
                Vec2::new(56.0, 24.0),
            )
            .on_hover_text("Play or pause the preview with audio (Space)")
            .clicked()
            {
                toggle_play = true;
            }
            if editor_control_button(ui, "<", dark, true)
                .on_hover_text("Back one frame")
                .clicked()
            {
                step_frame = -1;
            }
            if editor_control_button(ui, ">", dark, true)
                .on_hover_text("Forward one frame")
                .clicked()
            {
                step_frame = 1;
            }
            ui.add_space(8.0);
            if editor_control_button(ui, "✂", dark, cut_enabled)
                .on_hover_text("Split the clip under the playhead (X)")
                .clicked()
            {
                cut_clicked = true;
            }
            if editor_control_button(ui, "⎘", dark, duplicate_enabled)
                .on_hover_text("Duplicate the selected clip to its left (d)")
                .clicked()
            {
                duplicate_clicked = true;
            }
            if editor_control_button(ui, "🗑", dark, remove_enabled)
                .on_hover_text("Remove the selected clip or overlay (D)")
                .clicked()
            {
                remove_clicked = true;
            }
        });
        if toggle_play {
            self.toggle_editor_playback(ui.ctx());
        }
        if step_frame != 0 {
            self.step_editor_playhead(
                f64::from(step_frame) / f64::from(editor::project_fps(&self.editor.clips)),
            );
        }
        if cut_clicked {
            self.cut_editor_clip();
        }
        if duplicate_clicked && let Some(index) = self.editor.selected_clip {
            self.duplicate_editor_clip(index);
        }
        if remove_clicked {
            self.remove_selected_editor_item();
        }
        ui.add_space(8.0);
        self.editor_timeline(ui, dark);
        ui.add_space(12.0);
        self.editor_export_bar(ui, dark);
    }

    fn editor_export_bar(&mut self, ui: &mut egui::Ui, dark: bool) {
        let mut start_export = false;
        let mut cancel_export = false;
        Frame::new()
            .fill(card_bg(dark))
            .stroke(Stroke::new(1.0, border(dark)))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("// export")
                        .size(10.5)
                        .color(muted_text(dark)),
                );
                ui.add_space(6.0);
                ui.add_enabled_ui(!self.editor.export_running, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("format").size(11.0).color(faint_text(dark)));
                        for format in VideoFormat::ALL {
                            if choice_button(ui, format.label(), self.editor.format == format, dark)
                            {
                                self.editor.format = format;
                                self.editor.last_export = None;
                            }
                        }
                        ui.add_space(8.0);
                        ui.label(RichText::new("quality").size(11.0).color(faint_text(dark)));
                        for quality in editor::Quality::ALL {
                            if choice_button(
                                ui,
                                quality.label(),
                                self.editor.quality == quality,
                                dark,
                            ) {
                                self.editor.quality = quality;
                                self.editor.last_export = None;
                            }
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!(
                                "{} fps",
                                editor::project_fps(&self.editor.clips)
                            ))
                            .size(11.0)
                            .color(faint_text(dark)),
                        );
                    });
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if primary_button(
                        ui,
                        RichText::new("export").size(13.0).color(on_accent(dark)),
                        dark,
                        !self.editor.export_running && self.ffmpeg.is_ready(),
                        Vec2::new(120.0, 34.0),
                    )
                    .clicked()
                    {
                        start_export = true;
                    }
                    if self.editor.export_running {
                        if ui
                            .add_enabled(
                                !self.editor.export_cancelling,
                                egui::Button::new(RichText::new("cancel").size(12.0))
                                    .corner_radius(CornerRadius::ZERO)
                                    .min_size(Vec2::new(76.0, 30.0)),
                            )
                            .clicked()
                        {
                            cancel_export = true;
                        }
                        ui.spinner();
                        let status = if self.editor.export_cancelling {
                            "cancelling...".to_owned()
                        } else if let Some(fraction) = self.editor.export_progress {
                            format!("exporting... {:.0}%", fraction * 100.0)
                        } else {
                            "exporting...".to_owned()
                        };
                        ui.label(RichText::new(status).size(12.0).color(accent_text(dark)));
                    }
                });
                if let Some(fraction) = self.editor.export_progress
                    && self.editor.export_running
                {
                    ui.add_space(8.0);
                    progress_bar(ui, fraction, dark);
                }
                if let Some(error) = &self.editor.export_error {
                    ui.add_space(10.0);
                    warn_banner(ui, &format!("Export failed: {error}"), dark);
                }
                if let Some(outcome) = &self.editor.last_export {
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(accent_soft(dark))
                        .stroke(Stroke::new(1.0, accent_border(dark)))
                        .corner_radius(CornerRadius::ZERO)
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(RichText::new("[ok]").size(11.0).color(accent_text(dark)));
                                ui.label(
                                    RichText::new("exported")
                                        .size(12.0)
                                        .color(text_primary(dark)),
                                );
                            });
                            ui.add_space(3.0);
                            let output = outcome.output.display().to_string();
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&output).size(11.5).color(text_primary(dark)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&output);
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  {}  ·  {}x{}  ·  {}",
                                    image::format_bytes(outcome.size_bytes),
                                    video::format_duration(outcome.duration_seconds as f64),
                                    outcome.width,
                                    outcome.height,
                                    outcome.format.label()
                                ))
                                .size(11.0)
                                .color(muted_text(dark)),
                            );
                        });
                }
            });
        if start_export {
            self.begin_editor_export(ui.ctx());
        }
        if cancel_export && let Some(cancel) = &self.editor.export_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.editor.export_cancelling = true;
        }
    }

    fn begin_editor_export(&mut self, ctx: &egui::Context) {
        if self.editor.clips.is_empty() || self.editor.export_running {
            return;
        }
        self.stop_editor_playback();
        self.sanitize_editor_state();
        let (width, height) = editor::project_dimensions(&self.editor.clips);
        let suggested_name = editor::suggested_output_name(&self.editor.clips, self.editor.format);
        let start_dir = self
            .last_save_dir
            .as_deref()
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
            .or_else(|| {
                self.editor
                    .clips
                    .first()
                    .and_then(|clip| clip.info.path.parent().map(Path::to_path_buf))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = start_dir.join(suggested_name);
        match pick_video_save_file(&suggested, self.editor.format) {
            Ok(Some(path)) => {
                let output = video::normalize_output_path(&path, self.editor.format);
                let request = editor::ExportRequest {
                    clips: self.editor.clips.clone(),
                    overlays: self.editor.overlays.clone(),
                    width,
                    height,
                    format: self.editor.format,
                    quality: self.editor.quality,
                    output,
                };
                let (sender, receiver) = mpsc::channel();
                let cancel = Arc::new(AtomicBool::new(false));
                self.editor.export_job = Some(receiver);
                self.editor.export_cancel = Some(Arc::clone(&cancel));
                self.editor.export_running = true;
                self.editor.export_cancelling = false;
                self.editor.export_progress = None;
                self.editor.export_error = None;
                self.editor.last_export = None;
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let progress_sender = sender.clone();
                    let result = editor::export_with_progress(&request, &cancel, &mut |fraction| {
                        let _ = progress_sender.send(EditorJobMessage::Progress(fraction));
                    });
                    let _ = sender.send(EditorJobMessage::Finished(result));
                    ctx.request_repaint();
                });
            }
            Ok(None) => {}
            Err(error) => self.editor.export_error = Some(error),
        }
    }

    fn schedule_editor_preview(&mut self, ctx: &egui::Context, wanted: Option<PreviewRequest>) {
        let Some(wanted) = wanted else {
            return;
        };
        if self.editor.preview_texture_key.as_ref() == Some(&wanted.key)
            || self
                .editor
                .preview_job
                .as_ref()
                .is_some_and(|job| job.key == wanted.key)
        {
            return;
        }
        if self.editor.preview_job.is_some() {
            return;
        }
        let now = Instant::now();
        if self.editor.preview_scrubbing
            && self
                .editor
                .preview_last_scrub
                .is_some_and(|at| now.duration_since(at) < Duration::from_millis(70))
        {
            ctx.request_repaint_after(Duration::from_millis(40));
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let PreviewRequest {
            key,
            clip,
            local,
            width,
            height,
        } = wanted;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = editor::render_preview_frame(&clip, local, width, height);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
        self.editor.preview_job = Some(PreviewJob {
            key: key.clone(),
            receiver,
        });
        self.editor.preview_error = None;
    }

    fn editor_preview(&mut self, ui: &mut egui::Ui, dark: bool) {
        let total = editor::project_duration(&self.editor.clips);
        let (project_w, project_h) = editor::project_dimensions(&self.editor.clips);
        let playing = self.editor.playing;
        let project_fps = editor::project_fps(&self.editor.clips);
        let wanted = if playing {
            None
        } else {
            preview_request(&self.editor.clips, self.editor.playhead)
        };
        self.schedule_editor_preview(ui.ctx(), wanted.clone());

        let preview_texture = self.editor.preview_texture.clone();
        let texture_key = self.editor.preview_texture_key.clone();
        let wanted_key = wanted.as_ref().map(|request| request.key.clone());
        let playhead = self.editor.playhead;
        let preview_error = self.editor.preview_error.clone();

        Frame::new()
            .fill(card_bg(dark))
            .stroke(Stroke::new(1.0, border(dark)))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("// preview")
                            .size(10.5)
                            .color(muted_text(dark)),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} fps · {} / {}",
                                project_fps,
                                format_editor_time(playhead),
                                format_editor_time(total)
                            ))
                            .size(10.5)
                            .color(faint_text(dark)),
                        );
                    });
                });
                ui.add_space(6.0);

                let available = ui.available_width();
                let aspect = project_w as f32 / project_h.max(1) as f32;
                let mut display_w = available.max(80.0);
                let mut display_h = display_w / aspect.max(0.01);
                if display_h > 400.0 {
                    display_h = 400.0;
                    display_w = display_h * aspect.max(0.01);
                }
                let (canvas_rect, _response) = ui.allocate_exact_size(
                    Vec2::new(display_w.round().max(80.0), display_h.round().max(45.0)),
                    Sense::click_and_drag(),
                );

                let pointer = ui.input(|input| input.pointer.interact_pos());
                let primary_pressed = ui.input(|input| input.pointer.primary_pressed());
                let primary_down = ui.input(|input| input.pointer.primary_down());

                if primary_pressed && let Some(pointer) = pointer {
                    let hit = preview_overlay_hit(
                        &self.editor.overlays,
                        self.editor.selected_overlay,
                        playhead,
                        canvas_rect,
                        pointer,
                    );
                    match hit {
                        Some((index, kind)) => {
                            if self.editor.playing {
                                self.stop_editor_playback();
                            }
                            self.editor.selected_overlay = Some(index);
                            self.editor.selected_clip = None;
                            let drag = PreviewDrag {
                                overlay: index,
                                kind,
                                origin: self.editor.overlays[index].clone(),
                                start_pointer: pointer,
                            };
                            self.editor.begin_undo_gesture();
                            self.editor.preview_drag = Some(drag);
                        }
                        None if canvas_rect.contains(pointer) => {
                            self.editor.selected_overlay = None;
                        }
                        None => {}
                    }
                }

                let mut preview_changed = false;
                if primary_down
                    && let Some(pointer) = pointer
                    && let Some(drag) = &self.editor.preview_drag
                {
                    let dx = (pointer.x - drag.start_pointer.x) / canvas_rect.width().max(1.0);
                    let dy = (pointer.y - drag.start_pointer.y) / canvas_rect.height().max(1.0);
                    if let Some(overlay) = self.editor.overlays.get_mut(drag.overlay) {
                        let previous_kind = overlay.kind.clone();
                        match (drag.kind, &drag.origin.kind, &mut overlay.kind) {
                            (
                                PreviewDragKind::MoveBox,
                                editor::OverlayKind::Box {
                                    x,
                                    y,
                                    width,
                                    height,
                                },
                                editor::OverlayKind::Box { x: nx, y: ny, .. },
                            ) => {
                                *nx = (*x + dx).clamp(0.0, 1.0 - *width);
                                *ny = (*y + dy).clamp(0.0, 1.0 - *height);
                            }
                            (
                                PreviewDragKind::ResizeBox,
                                editor::OverlayKind::Box { x, y, .. },
                                editor::OverlayKind::Box { width, height, .. },
                            ) => {
                                let origin = match &drag.origin.kind {
                                    editor::OverlayKind::Box { width, height, .. } => {
                                        (*width, *height)
                                    }
                                    _ => (0.3, 0.3),
                                };
                                *width = (origin.0 + dx).clamp(0.03, 1.0 - *x);
                                *height = (origin.1 + dy).clamp(0.03, 1.0 - *y);
                            }
                            (
                                PreviewDragKind::MoveText,
                                editor::OverlayKind::Text { x, y, .. },
                                editor::OverlayKind::Text { x: nx, y: ny, .. },
                            ) => {
                                let origin_bounds = overlay_bounds(&drag.origin, canvas_rect);
                                let max_x = (1.0
                                    - origin_bounds.width() / canvas_rect.width().max(1.0))
                                .max(0.0);
                                let max_y = (1.0
                                    - origin_bounds.height() / canvas_rect.height().max(1.0))
                                .max(0.0);
                                *nx = (*x + dx).clamp(0.0, max_x);
                                *ny = (*y + dy).clamp(0.0, max_y);
                            }
                            (
                                PreviewDragKind::ResizeText,
                                editor::OverlayKind::Text {
                                    x,
                                    size,
                                    width,
                                    wrap,
                                    ..
                                },
                                editor::OverlayKind::Text {
                                    size: new_size,
                                    width: new_width,
                                    ..
                                },
                            ) => {
                                if *wrap {
                                    *new_width = (*width + dx).clamp(0.03, (1.0 - *x).max(0.03));
                                }
                                *new_size =
                                    (*size + dy / editor::TEXT_LINE_HEIGHT_RATIO).clamp(0.02, 0.4);
                            }
                            _ => {}
                        }
                        if overlay.kind != previous_kind {
                            preview_changed = true;
                        }
                    }
                    self.editor.last_export = None;
                }
                if preview_changed {
                    self.editor.mark_pending_undo_dirty();
                }
                if !primary_down && self.editor.preview_drag.take().is_some() {
                    self.editor.finish_undo_gesture();
                }

                let preview_cursor = if let Some(drag) = self.editor.preview_drag.as_ref() {
                    Some(match drag.kind {
                        PreviewDragKind::MoveBox | PreviewDragKind::MoveText => {
                            CursorIcon::Grabbing
                        }
                        PreviewDragKind::ResizeBox | PreviewDragKind::ResizeText => {
                            CursorIcon::ResizeNwSe
                        }
                    })
                } else if let Some(pointer) = pointer
                    && let Some((_, kind)) = preview_overlay_hit(
                        &self.editor.overlays,
                        self.editor.selected_overlay,
                        playhead,
                        canvas_rect,
                        pointer,
                    )
                {
                    Some(match kind {
                        PreviewDragKind::MoveBox | PreviewDragKind::MoveText => CursorIcon::Grab,
                        PreviewDragKind::ResizeBox | PreviewDragKind::ResizeText => {
                            CursorIcon::ResizeNwSe
                        }
                    })
                } else {
                    None
                };
                if let Some(cursor) = preview_cursor {
                    ui.ctx().set_cursor_icon(cursor);
                }

                let painter = ui.painter_at(canvas_rect);
                painter.rect_filled(canvas_rect, CornerRadius::ZERO, Color32::BLACK);
                let texture_matches = if playing {
                    preview_texture.is_some()
                } else {
                    match (&preview_texture, &texture_key) {
                        (Some(_), Some(key)) => wanted_key.as_ref() == Some(key),
                        _ => false,
                    }
                };
                if texture_matches && let Some(texture) = &preview_texture {
                    painter.image(
                        texture.id(),
                        canvas_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    painter.text(
                        canvas_rect.center(),
                        Align2::CENTER_CENTER,
                        if playing {
                            "starting playback..."
                        } else {
                            "rendering preview..."
                        },
                        FontId::monospace(11.5),
                        muted_text(dark),
                    );
                }

                for (index, overlay) in self.editor.overlays.iter().enumerate() {
                    if !overlay.active_at(playhead) {
                        continue;
                    }
                    let bounds = overlay_bounds(overlay, canvas_rect);
                    match &overlay.kind {
                        editor::OverlayKind::Box { .. } => {
                            painter.rect_filled(bounds, CornerRadius::ZERO, Color32::BLACK);
                        }
                        editor::OverlayKind::Text {
                            text,
                            size,
                            width,
                            wrap,
                            ..
                        } => {
                            if !text.is_empty() {
                                let layout =
                                    text_overlay_layout(text, *size, *width, *wrap, canvas_rect);
                                let border = (layout.font_px / 12.0).round().max(1.0);
                                let pos = bounds.left_top();
                                let font = FontId::proportional(layout.font_px);
                                for (line_index, line) in layout.lines.iter().enumerate() {
                                    if line.is_empty() {
                                        continue;
                                    }
                                    let line_pos = pos
                                        + Vec2::new(0.0, line_index as f32 * layout.line_height);
                                    for (ox, oy) in [
                                        (-border, 0.0),
                                        (border, 0.0),
                                        (0.0, -border),
                                        (0.0, border),
                                        (-border, -border),
                                        (border, -border),
                                        (-border, border),
                                        (border, border),
                                    ] {
                                        painter.text(
                                            line_pos + Vec2::new(ox, oy),
                                            Align2::LEFT_TOP,
                                            line,
                                            font.clone(),
                                            Color32::BLACK,
                                        );
                                    }
                                    painter.text(
                                        line_pos,
                                        Align2::LEFT_TOP,
                                        line,
                                        font.clone(),
                                        Color32::WHITE,
                                    );
                                }
                            }
                        }
                    }
                    if self.editor.selected_overlay == Some(index) {
                        painter.rect_stroke(
                            bounds,
                            CornerRadius::ZERO,
                            Stroke::new(1.0, accent_fill(dark)),
                            StrokeKind::Inside,
                        );
                        let handle = overlay_handle_rect(bounds);
                        let resizing = self.editor.preview_drag.as_ref().is_some_and(|drag| {
                            drag.overlay == index
                                && matches!(
                                    drag.kind,
                                    PreviewDragKind::ResizeBox | PreviewDragKind::ResizeText
                                )
                        });
                        let handle_active = resizing
                            || pointer.is_some_and(|pointer| {
                                overlay_handle_hit_rect(bounds).contains(pointer)
                            });
                        painter.rect_filled(
                            handle,
                            CornerRadius::ZERO,
                            if handle_active {
                                accent_hover_fill(dark)
                            } else {
                                accent_fill(dark)
                            },
                        );
                        painter.rect_stroke(
                            handle,
                            CornerRadius::ZERO,
                            Stroke::new(1.0, page_bg(dark)),
                            StrokeKind::Inside,
                        );
                    }
                }
                painter.rect_stroke(
                    canvas_rect,
                    CornerRadius::ZERO,
                    Stroke::new(1.0, border_strong(dark)),
                    StrokeKind::Inside,
                );
                if let Some(error) = &preview_error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(error).size(11.0).color(warn_color(dark)));
                }
            });
    }

    fn editor_inspector(&mut self, ui: &mut egui::Ui, dark: bool) {
        let mut inspector_edited = false;
        let undo_before = self.editor.snapshot();
        let mut undo_field_change = false;
        Frame::new()
            .fill(card_bg(dark))
            .stroke(Stroke::new(1.0, border(dark)))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("// inspector")
                        .size(10.5)
                        .color(muted_text(dark)),
                );
                ui.add_space(6.0);
                let total = editor::project_duration(&self.editor.clips);
                let selected_render_key = self
                    .editor
                    .selected_clip
                    .and_then(|index| self.editor.clips.get(index))
                    .filter(|clip| clip.smooth_motion)
                    .map(|clip| editor::render_cache_key(clip, &self.editor.clips));
                let selected_render_ready = selected_render_key.as_ref().is_some_and(|key| {
                    self.editor
                        .render_cache
                        .get(key)
                        .is_some_and(|path| path.is_file())
                });
                let render_job_key = self.editor.render_job.as_ref().map(|job| job.key.clone());
                let selected_render_busy = selected_render_key
                    .as_ref()
                    .is_some_and(|key| render_job_key.as_ref() == Some(key));
                let render_job_other = render_job_key.is_some() && !selected_render_busy;
                let render_progress = self.editor.render_progress;
                let render_cancelling = self.editor.render_cancelling;
                let selected_render_error =
                    selected_render_key.as_ref().and_then(|key| {
                        self.editor
                            .render_error
                            .as_ref()
                            .filter(|(error_key, _)| error_key == key)
                            .map(|(_, message)| message.clone())
                    });

                if let Some(index) = self.editor.selected_overlay {
                    let overlay_count = self.editor.overlays.len();
                    let mut remove_overlay = false;
                    let mut move_overlay: Option<bool> = None;
                    let mut changed = false;
                    if let Some(overlay) = self.editor.overlays.get_mut(index) {
                        let is_box = matches!(overlay.kind, editor::OverlayKind::Box { .. });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(if is_box { "[box]" } else { "[text]" })
                                    .size(11.0)
                                    .color(accent_text(dark)),
                            );
                            ui.label(
                                RichText::new(format!("overlay {}", index + 1))
                                    .size(12.5)
                                    .color(text_primary(dark)),
                            );
                        });
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let move_up = egui::Button::new(RichText::new("move up").size(11.0))
                                .corner_radius(CornerRadius::ZERO)
                                .min_size(Vec2::new(0.0, 24.0));
                            if ui
                                .add_enabled(index + 1 < overlay_count, move_up)
                                .on_hover_text("Move overlay up (above the other overlay)")
                                .clicked()
                            {
                                move_overlay = Some(true);
                            }
                            let move_down =
                                egui::Button::new(RichText::new("move down").size(11.0))
                                    .corner_radius(CornerRadius::ZERO)
                                    .min_size(Vec2::new(0.0, 24.0));
                            if ui
                                .add_enabled(index > 0, move_down)
                                .on_hover_text("Move overlay down (below the other overlay)")
                                .clicked()
                            {
                                move_overlay = Some(false);
                            }
                            let remove = egui::Button::new(RichText::new("remove").size(11.0))
                                .corner_radius(CornerRadius::ZERO)
                                .min_size(Vec2::new(0.0, 24.0));
                            if ui
                                .add(remove)
                                .on_hover_text("Remove this overlay (D)")
                                .clicked()
                            {
                                remove_overlay = true;
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("// timing — drag ends on the timeline too")
                                .size(10.0)
                                .color(faint_text(dark)),
                        );
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("start").size(11.5).color(muted_text(dark)));
                            let mut start = overlay.start;
                            let max_start = (total - overlay.duration).max(0.0);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut start)
                                        .speed(0.05)
                                        .range(0.0..=max_start)
                                        .suffix(" s"),
                                )
                                .changed()
                            {
                                overlay.start = start;
                                changed = true;
                            }
                            ui.label(
                                RichText::new(format_editor_time(overlay.start))
                                    .size(10.5)
                                    .color(faint_text(dark)),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("duration").size(11.5).color(muted_text(dark)));
                            let mut duration = overlay.duration;
                            let min_d = editor::MIN_OVERLAY_DURATION.min(total);
                            let max_d = (total - overlay.start).max(min_d);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut duration)
                                        .speed(0.05)
                                        .range(min_d..=max_d)
                                        .suffix(" s"),
                                )
                                .changed()
                            {
                                overlay.duration = duration;
                                changed = true;
                            }
                            ui.label(
                                RichText::new(format!(
                                    "ends {}",
                                    format_editor_time(overlay.end())
                                ))
                                .size(10.5)
                                .color(faint_text(dark)),
                            );
                        });
                        ui.add_space(8.0);
                        match &mut overlay.kind {
                            editor::OverlayKind::Box {
                                x,
                                y,
                                width,
                                height,
                            } => {
                                ui.label(
                                    RichText::new("// box")
                                        .size(10.0)
                                        .color(faint_text(dark)),
                                );
                                ui.add_space(3.0);
                                let mut px = *x * 100.0;
                                let mut py = *y * 100.0;
                                let mut pw = *width * 100.0;
                                let mut ph = *height * 100.0;
                                let mut edited = false;
                                edited |= percent_field(ui, "x", &mut px, 0.0, 100.0);
                                edited |= percent_field(ui, "y", &mut py, 0.0, 100.0);
                                edited |= percent_field(ui, "width", &mut pw, 3.0, 100.0);
                                edited |= percent_field(ui, "height", &mut ph, 3.0, 100.0);
                                if edited {
                                    let w = (pw / 100.0).clamp(0.03, 1.0);
                                    let h = (ph / 100.0).clamp(0.03, 1.0);
                                    *width = w;
                                    *height = h;
                                    *x = (px / 100.0).clamp(0.0, 1.0 - w);
                                    *y = (py / 100.0).clamp(0.0, 1.0 - h);
                                    changed = true;
                                }
                            }
                            editor::OverlayKind::Text {
                                text,
                                x,
                                y,
                                size,
                                width,
                                wrap,
                            } => {
                                ui.label(
                                    RichText::new("// text").size(10.0).color(faint_text(dark)),
                                );
                                ui.add_space(3.0);
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(text)
                                            .desired_width(f32::INFINITY)
                                            .font(FontId::monospace(12.0)),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let wrap_response = ui
                                        .add(egui::Checkbox::new(
                                            wrap,
                                            RichText::new("wrap text").size(11.5),
                                        ))
                                        .on_hover_text("Wrap text at the box width below");
                                    if wrap_response.changed() {
                                        if *wrap {
                                            *width = width.clamp(0.03, 1.0);
                                            *x = x.clamp(0.0, (1.0 - *width).max(0.0));
                                        }
                                        changed = true;
                                    }
                                    if *wrap {
                                        ui.label(
                                            RichText::new("at box width")
                                                .size(10.0)
                                                .color(faint_text(dark)),
                                        );
                                    }
                                });
                                ui.add_space(4.0);
                                let mut px = *x * 100.0;
                                let mut py = *y * 100.0;
                                let mut pwidth = *width * 100.0;
                                let mut psize = *size * 100.0;
                                let mut edited = false;
                                edited |= percent_field(ui, "x", &mut px, 0.0, 100.0);
                                edited |= percent_field(ui, "y", &mut py, 0.0, 100.0);
                                if *wrap {
                                    edited |= percent_field(ui, "width", &mut pwidth, 3.0, 100.0);
                                }
                                edited |= percent_field(ui, "size", &mut psize, 2.0, 40.0);
                                if edited {
                                    let w = (pwidth / 100.0).clamp(0.03, 1.0);
                                    *width = w;
                                    if *wrap {
                                        *x = (px / 100.0).clamp(0.0, (1.0 - w).max(0.0));
                                    } else {
                                        *x = (px / 100.0).clamp(0.0, 0.98);
                                    }
                                    *y = (py / 100.0).clamp(0.0, 0.95);
                                    *size = (psize / 100.0).clamp(0.02, 0.4);
                                    changed = true;
                                }
                            }
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "drag in the preview to move · corner handle resizes · \
                                 drag bar edges to time it · up/down changes the stacking order",
                            )
                            .size(10.0)
                            .color(faint_text(dark)),
                        );
                    }
                    if remove_overlay {
                        self.remove_editor_overlay(index);
                        inspector_edited = true;
                    } else if let Some(up) = move_overlay {
                        self.move_editor_overlay(index, up);
                        inspector_edited = true;
                    } else if changed {
                        undo_field_change = true;
                        self.editor.last_export = None;
                        inspector_edited = true;
                    }
                } else if let Some(index) = self.editor.selected_clip {
                    enum ClipAction {
                        Earlier,
                        Later,
                        Duplicate,
                        Cut,
                        Remove,
                    }
                    let can_cut =
                        editor::can_cut_clip(&self.editor.clips, index, self.editor.playhead);
                    let mut action = None;
                    let mut trim_changed = false;
                    let mut speed_changed = false;
                    let mut frame_changed = false;
                    let mut start_render = false;
                    let mut cancel_render = false;
                    if let Some(clip) = self.editor.clips.get_mut(index) {
                        let name = clip.info.file_name();
                        let source_width = clip.info.width;
                        let source_height = clip.info.height;
                        let source_duration = clip.info.duration;
                        let source_fps = clip.info.fps;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(format!("[{}]", index + 1))
                                    .size(11.0)
                                    .color(accent_text(dark)),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&name).size(12.5).color(text_primary(dark)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&name);
                        });
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!(
                                "{source_width}x{source_height} · {} fps source · {} timeline · {}",
                                format_source_fps(source_fps),
                                format_editor_time(clip.duration()),
                                format_speed_label(clip.speed_factor())
                            ))
                            .size(10.5)
                            .color(muted_text(dark)),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("// trim — drag clip edges on the timeline too")
                                .size(10.0)
                                .color(faint_text(dark)),
                        );
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("in").size(11.5).color(muted_text(dark)));
                            let mut in_point = clip.in_point;
                            let max_in = (clip.out_point - clip.min_source_span())
                                .max(clip.in_point)
                                .max(0.0);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut in_point)
                                        .speed(0.05)
                                        .range(0.0..=max_in)
                                        .suffix(" s"),
                                )
                                .changed()
                            {
                                clip.set_in_point(in_point);
                                trim_changed = true;
                            }
                            ui.label(RichText::new("out").size(11.5).color(muted_text(dark)));
                            let mut out_point = clip.out_point;
                            let min_out = (clip.in_point + clip.min_source_span())
                                .min(source_duration)
                                .min(clip.out_point);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut out_point)
                                        .speed(0.05)
                                        .range(min_out..=source_duration)
                                        .suffix(" s"),
                                )
                                .changed()
                            {
                                clip.set_out_point(out_point);
                                trim_changed = true;
                            }
                        });
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("// speed — changes timeline length and audio")
                                .size(10.0)
                                .color(faint_text(dark)),
                        );
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(RichText::new("speed").size(11.5).color(muted_text(dark)));
                            let mut speed = clip.speed;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut speed)
                                        .speed(0.05)
                                        .range(editor::MIN_CLIP_SPEED..=editor::MAX_CLIP_SPEED)
                                        .max_decimals(2)
                                        .suffix("x"),
                                )
                                .on_hover_text("Below 1x slows down; above 1x speeds up")
                                .changed()
                            {
                                clip.set_speed(speed);
                                speed_changed = true;
                            }
                            if ui
                                .add(egui::Checkbox::new(
                                    &mut clip.keep_pitch,
                                    RichText::new("keep pitch").size(11.5),
                                ))
                                .on_hover_text(
                                    "Keep audio pitch unchanged when the clip is sped up or slowed down",
                                )
                                .changed()
                            {
                                speed_changed = true;
                            }
                        });
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for (label, value) in [
                                ("0.5x", 0.5),
                                ("0.75x", 0.75),
                                ("1x", 1.0),
                                ("1.25x", 1.25),
                                ("1.5x", 1.5),
                                ("2x", 2.0),
                            ] {
                                let active = (clip.speed_factor() - value).abs() < 0.005;
                                let text_color = if active {
                                    accent_text(dark)
                                } else {
                                    text_primary(dark)
                                };
                                if toggle_button(
                                    ui,
                                    RichText::new(label).size(10.5).color(text_color),
                                    dark,
                                    true,
                                    Vec2::new(0.0, 24.0),
                                    active,
                                )
                                .on_hover_text(format!(
                                    "Set clip speed to {label} and keep pitch {}",
                                    if clip.keep_pitch { "on" } else { "off" }
                                ))
                                .clicked()
                                {
                                    clip.set_speed(value);
                                    speed_changed = true;
                                }
                            }
                        });
                        ui.add_space(8.0);
                        let target_fps = clip.target_fps();
                        ui.label(
                            RichText::new("// frame gen — minterpolate smooths motion")
                                .size(10.0)
                                .color(faint_text(dark)),
                        );
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add(egui::Checkbox::new(
                                    &mut clip.smooth_motion,
                                    RichText::new("smooth motion").size(11.5),
                                ))
                                .on_hover_text(
                                    "Generate in-between frames with ffmpeg minterpolate \
                                     (also works when the clip is not slowed down). \
                                     CPU-heavy; render the clip for smooth cached preview playback.",
                                )
                                .changed()
                            {
                                frame_changed = true;
                            }
                            ui.label(
                                RichText::new(format!("-> {target_fps} fps"))
                                    .size(11.0)
                                    .color(if clip.smooth_motion {
                                        accent_text(dark)
                                    } else {
                                        muted_text(dark)
                                    }),
                            )
                            .on_hover_text(
                                "Clip target = source fps × frames ÷ speed (min 30); project fps \
                                 is the highest clip target",
                            );
                        });
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(RichText::new("frames").size(11.5).color(muted_text(dark)));
                            for (label, value) in [("1x", 1_u8), ("2x", 2), ("3x", 3)] {
                                let active = clip.frame_multiplier_factor() == u32::from(value);
                                let text_color = if active {
                                    accent_text(dark)
                                } else {
                                    text_primary(dark)
                                };
                                if toggle_button(
                                    ui,
                                    RichText::new(label).size(10.5).color(text_color),
                                    dark,
                                    true,
                                    Vec2::new(0.0, 24.0),
                                    active,
                                )
                                .on_hover_text(match value {
                                    1 => "Speed-compensated: source fps ÷ speed",
                                    2 => "Double the generated frame rate",
                                    _ => "Triple the generated frame rate",
                                })
                                .clicked()
                                {
                                    clip.frame_multiplier = value;
                                    frame_changed = true;
                                }
                            }
                        });
                        if clip.smooth_motion {
                            ui.add_space(3.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if selected_render_busy {
                                    let cancel_label = if render_cancelling {
                                        "cancelling..."
                                    } else {
                                        "cancel"
                                    };
                                    if ui
                                        .add_enabled(
                                            !render_cancelling,
                                            egui::Button::new(
                                                RichText::new(cancel_label).size(10.5),
                                            )
                                            .corner_radius(CornerRadius::ZERO)
                                            .min_size(Vec2::new(0.0, 24.0)),
                                        )
                                        .clicked()
                                    {
                                        cancel_render = true;
                                    }
                                    if !render_cancelling {
                                        ui.spinner();
                                    }
                                    let label = if render_cancelling {
                                        "cancelling...".to_owned()
                                    } else if let Some(fraction) = render_progress {
                                        format!("rendering... {:.0}%", fraction * 100.0)
                                    } else {
                                        "rendering...".to_owned()
                                    };
                                    ui.label(
                                        RichText::new(label)
                                            .size(10.5)
                                            .color(accent_text(dark)),
                                    );
                                } else if selected_render_ready {
                                    ui.label(
                                        RichText::new("[cached]")
                                            .size(10.5)
                                            .color(accent_text(dark)),
                                    );
                                    ui.label(
                                        RichText::new("smooth preview ready")
                                            .size(10.5)
                                            .color(muted_text(dark)),
                                    );
                                } else if render_job_other {
                                    ui.label(
                                        RichText::new("render in progress...")
                                            .size(10.5)
                                            .color(muted_text(dark)),
                                    );
                                    if ui
                                        .add_enabled(
                                            !render_cancelling,
                                            egui::Button::new(
                                                RichText::new(if render_cancelling {
                                                    "cancelling..."
                                                } else {
                                                    "cancel"
                                                })
                                                .size(10.5),
                                            )
                                            .corner_radius(CornerRadius::ZERO)
                                            .min_size(Vec2::new(0.0, 24.0)),
                                        )
                                        .clicked()
                                    {
                                        cancel_render = true;
                                    }
                                } else {
                                    if toggle_button(
                                        ui,
                                        RichText::new("render")
                                            .size(10.5)
                                            .color(accent_text(dark)),
                                        dark,
                                        true,
                                        Vec2::new(0.0, 24.0),
                                        true,
                                    )
                                    .on_hover_text(
                                        "Render this clip's smooth-motion frames to a cache \
                                         so preview playback stays smooth",
                                    )
                                    .clicked()
                                    {
                                        start_render = true;
                                    }
                                    ui.label(
                                        RichText::new("live fallback")
                                            .size(10.0)
                                            .color(faint_text(dark)),
                                    )
                                    .on_hover_text(
                                        "Playback runs ffmpeg minterpolate live until this clip \
                                         is rendered",
                                    );
                                }
                            });
                            if let Some(error) = &selected_render_error {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(format!("render failed: {error}"))
                                        .size(10.0)
                                        .color(warn_color(dark)),
                                );
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let earlier = egui::Button::new(RichText::new("<- earlier").size(11.0))
                                .corner_radius(CornerRadius::ZERO);
                            if ui.add_enabled(index > 0, earlier).clicked() {
                                action = Some(ClipAction::Earlier);
                            }
                            let later = egui::Button::new(RichText::new("later ->").size(11.0))
                                .corner_radius(CornerRadius::ZERO);
                            if ui
                                .add_enabled(index + 1 < self.editor.clips.len(), later)
                                .clicked()
                            {
                                action = Some(ClipAction::Later);
                            }
                            let duplicate =
                                egui::Button::new(RichText::new("duplicate").size(11.0))
                                    .corner_radius(CornerRadius::ZERO);
                            if ui
                                .add(duplicate)
                                .on_hover_text("Duplicate this clip to its left (d)")
                                .clicked()
                            {
                                action = Some(ClipAction::Duplicate);
                            }
                            let cut = egui::Button::new(RichText::new("cut").size(11.0))
                                .corner_radius(CornerRadius::ZERO);
                            if ui
                                .add_enabled(can_cut, cut)
                                .on_hover_text("Split this clip at the playhead (X)")
                                .clicked()
                            {
                                action = Some(ClipAction::Cut);
                            }
                            let remove = egui::Button::new(RichText::new("remove").size(11.0))
                                .corner_radius(CornerRadius::ZERO);
                            if ui
                                .add(remove)
                                .on_hover_text("Remove this clip (D)")
                                .clicked()
                            {
                                action = Some(ClipAction::Remove);
                            }
                        });
                    }
                    if trim_changed || speed_changed || frame_changed {
                        undo_field_change = true;
                        self.sanitize_editor_state();
                        self.editor.last_export = None;
                        inspector_edited = true;
                    }
                    if start_render {
                        self.begin_editor_render(ui.ctx());
                    }
                    if cancel_render {
                        self.cancel_editor_render();
                    }
                    match action {
                        Some(ClipAction::Earlier) => {
                            self.reorder_editor_clip(index, index - 1);
                            self.editor.selected_clip = Some(index - 1);
                            inspector_edited = true;
                        }
                        Some(ClipAction::Later) => {
                            self.reorder_editor_clip(index, index + 1);
                            self.editor.selected_clip = Some(index + 1);
                            inspector_edited = true;
                        }
                        Some(ClipAction::Duplicate) => {
                            self.duplicate_editor_clip(index);
                            inspector_edited = true;
                        }
                        Some(ClipAction::Cut) => {
                            self.cut_editor_clip();
                            inspector_edited = true;
                        }
                        Some(ClipAction::Remove) => {
                            self.remove_editor_clip(index);
                            inspector_edited = true;
                        }
                        None => {}
                    }
                } else {
                    ui.label(
                        RichText::new(
                            "Select a clip, box or text to edit it. Scrub the timeline \
                             ruler to preview any moment.",
                        )
                        .size(11.5)
                        .color(muted_text(dark)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "X cuts at the playhead; d duplicates the selected clip; D removes \
                             the selection; left/right arrows step 1 s; Ctrl+Z undoes and \
                             Ctrl+Y redoes; right-click a clip or overlay for actions.",
                        )
                        .size(11.0)
                        .color(faint_text(dark)),
                    );
                }
            });
        if undo_field_change {
            if self.editor.pending_undo.is_none() {
                self.editor.pending_undo = Some(undo_before);
            }
            self.editor.mark_pending_undo_dirty();
        }
        if inspector_edited {
            self.stop_editor_playback();
        }
        let pointer_down = ui.input(|input| input.pointer.any_down());
        if self.editor.timeline_drag.is_none()
            && !pointer_down
            && !ui.ctx().egui_wants_keyboard_input()
        {
            self.editor.finish_undo_gesture();
        }
    }

    fn set_editor_playhead(&mut self, time: f64) {
        let total = editor::project_duration(&self.editor.clips);
        let time = time.clamp(0.0, total);
        if (time - self.editor.playhead).abs() > 1e-6 {
            self.editor.playhead = time;
            self.editor.preview_last_scrub = Some(Instant::now());
            self.editor.preview_scrubbing = true;
        }
    }

    fn editor_timeline(&mut self, ui: &mut egui::Ui, dark: bool) {
        let total = editor::project_duration(&self.editor.clips);
        let rows = overlay_rows(&self.editor.overlays);
        let row_count = rows.iter().copied().max().map_or(1, |row| row + 1);
        let label_w = 68.0_f32;
        let height = 72.0 + row_count as f32 * 24.0 + 18.0;
        let (rect, response) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), height),
            Sense::click_and_drag(),
        );
        let track_left = rect.left() + label_w;
        let track_w = (rect.right() - 8.0 - track_left).max(1.0);
        self.editor.timeline_view_width = track_w;
        let locked_pps = self.editor.timeline_drag.and_then(TimelineDrag::locked_pps);
        let pps = timeline_effective_pps(self.editor.timeline_pps, total, track_w, locked_pps);
        let (_, max_scroll) = timeline_scroll_limits(total, pps, track_w);
        self.editor.timeline_scroll = self.editor.timeline_scroll.clamp(0.0, max_scroll);
        if self.editor.playing && max_scroll > 0.0 {
            let playhead_content_x = self.editor.playhead as f32 * pps;
            let scroll = self.editor.timeline_scroll;
            let margin = 24.0_f32.min(track_w * 0.2);
            if playhead_content_x > scroll + track_w - margin {
                self.editor.timeline_scroll =
                    (playhead_content_x - track_w + margin).clamp(0.0, max_scroll);
            } else if playhead_content_x < scroll + margin {
                self.editor.timeline_scroll = (playhead_content_x - margin).clamp(0.0, max_scroll);
            }
        }
        let scroll = self.editor.timeline_scroll;
        let geom = TimelineGeometry::new(
            rect,
            track_left,
            track_w,
            total,
            pps,
            scroll,
            &self.editor.clips,
            &self.editor.overlays,
            &rows,
        );

        let pointer = ui.input(|input| input.pointer.interact_pos());
        let primary_pressed = ui.input(|input| input.pointer.primary_pressed());
        let primary_down = ui.input(|input| input.pointer.primary_down());
        let primary_released = ui.input(|input| input.pointer.primary_released());

        if response.contains_pointer() && geom.max_scroll > 0.0 {
            let (dx, dy) =
                ui.input(|input| (input.smooth_scroll_delta.x, input.smooth_scroll_delta.y));
            // A plain vertical wheel scrolls the timeline horizontally while the
            // pointer is over it; the page itself scrolls everywhere else.
            let horizontal = if dx.abs() > 0.01 { dx } else { dy };
            if horizontal.abs() > 0.01 {
                self.editor.timeline_scroll =
                    (self.editor.timeline_scroll - horizontal).clamp(0.0, geom.max_scroll);
                ui.input_mut(|input| {
                    input.smooth_scroll_delta = Vec2::ZERO;
                });
            }
        }

        if response.secondary_clicked()
            && let Some(pointer) = ui.input(|input| input.pointer.interact_pos())
            && !geom.scrollbar_hit().contains(pointer)
        {
            self.stop_editor_playback();
            let mut target = None;
            for index in (0..self.editor.overlays.len()).rev() {
                if geom.overlay_rects[index].contains(pointer) {
                    target = Some(ContextTarget::Overlay(index));
                    break;
                }
            }
            if target.is_none()
                && pointer.x >= track_left
                && pointer.y >= geom.video.top()
                && pointer.y <= geom.video.bottom()
                && let Some(index) = geom
                    .clip_rects
                    .iter()
                    .position(|crect| pointer.x >= crect.left() && pointer.x <= crect.right())
            {
                target = Some(ContextTarget::Clip(index));
            }
            self.editor.context_target = target;
            match target {
                Some(ContextTarget::Clip(index)) => {
                    self.editor.selected_clip = Some(index);
                    self.editor.selected_overlay = None;
                }
                Some(ContextTarget::Overlay(index)) => {
                    self.editor.selected_overlay = Some(index);
                    self.editor.selected_clip = None;
                }
                None => {}
            }
        }

        if primary_pressed
            && response.contains_pointer()
            && let Some(pointer) = pointer
            && rect.contains(pointer)
            && pointer.x >= track_left
        {
            if self.editor.playing {
                self.stop_editor_playback();
                self.editor.preview_texture_key = None;
            }
            self.editor.context_target = None;
            self.editor.finish_undo_gesture();
            if geom.scrollbar_hit().contains(pointer) {
                if geom.max_scroll > 0.0 {
                    let thumb = geom.scrollbar_thumb();
                    let grab = if thumb.contains(pointer) {
                        pointer.x - thumb.left()
                    } else {
                        let grab = thumb.width() * 0.5;
                        let travel = (geom.scrollbar.width() - thumb.width()).max(1.0);
                        let frac =
                            ((pointer.x - grab - geom.scrollbar.left()) / travel).clamp(0.0, 1.0);
                        self.editor.timeline_scroll = frac * geom.max_scroll;
                        grab
                    };
                    self.editor.timeline_drag = Some(TimelineDrag::Scrollbar { grab });
                }
            } else if geom.ruler.contains(pointer) {
                self.editor.timeline_drag = Some(TimelineDrag::Scrub { start_x: pointer.x });
                self.set_editor_playhead(geom.time_for(pointer.x));
            } else {
                let mut hit_overlay = None;
                for index in (0..self.editor.overlays.len()).rev() {
                    let orect = geom.overlay_rects[index];
                    if orect.contains(pointer) {
                        let dl = (pointer.x - orect.left()).abs();
                        let dr = (orect.right() - pointer.x).abs();
                        let zone = if dl <= 5.0 && dl <= dr {
                            0
                        } else if dr <= 5.0 {
                            2
                        } else {
                            1
                        };
                        hit_overlay = Some((index, zone));
                        break;
                    }
                }
                if let Some((index, zone)) = hit_overlay {
                    self.editor.selected_overlay = Some(index);
                    self.editor.selected_clip = None;
                    let overlay = &self.editor.overlays[index];
                    let origin_start = overlay.start;
                    let origin_duration = overlay.duration;
                    let origin_end = overlay.end();
                    let drag = match zone {
                        0 => TimelineDrag::OverlayTrimStart {
                            index,
                            start_x: pointer.x,
                            start_scroll: scroll,
                            origin_start,
                            origin_end,
                            pps,
                        },
                        2 => TimelineDrag::OverlayTrimEnd {
                            index,
                            start_x: pointer.x,
                            start_scroll: scroll,
                            origin_duration,
                            pps,
                        },
                        _ => TimelineDrag::OverlayMove {
                            index,
                            start_x: pointer.x,
                            start_scroll: scroll,
                            origin: origin_start,
                            pps,
                        },
                    };
                    self.editor.begin_undo_gesture();
                    self.editor.timeline_drag = Some(drag);
                } else if geom.video.contains(pointer) {
                    let mut hit_clip = None;
                    for (index, crect) in geom.clip_rects.iter().enumerate() {
                        if crect.contains(pointer) {
                            let dl = (pointer.x - crect.left()).abs();
                            let dr = (crect.right() - pointer.x).abs();
                            let zone = if dl <= 6.0 && dl <= dr {
                                0
                            } else if dr <= 6.0 {
                                2
                            } else {
                                1
                            };
                            hit_clip = Some((index, zone));
                            break;
                        }
                    }
                    if let Some((index, zone)) = hit_clip {
                        self.editor.selected_clip = Some(index);
                        self.editor.selected_overlay = None;
                        let clip = &self.editor.clips[index];
                        let drag = match zone {
                            0 => TimelineDrag::ClipTrimIn {
                                index,
                                start_x: pointer.x,
                                start_scroll: scroll,
                                origin: clip.in_point,
                                pps,
                            },
                            2 => TimelineDrag::ClipTrimOut {
                                index,
                                start_x: pointer.x,
                                start_scroll: scroll,
                                origin: clip.out_point,
                                pps,
                            },
                            _ => TimelineDrag::ClipMove {
                                index,
                                start_x: pointer.x,
                                moved: false,
                            },
                        };
                        self.editor.begin_undo_gesture();
                        self.editor.timeline_drag = Some(drag);
                    }
                } else {
                    self.editor.timeline_drag = Some(TimelineDrag::Scrub { start_x: pointer.x });
                    self.set_editor_playhead(geom.time_for(pointer.x));
                }
            }
        }

        let can_auto_scroll = primary_down
            && pointer.is_some_and(|pointer| {
                self.editor
                    .timeline_drag
                    .is_some_and(|drag| drag.auto_scrolls(pointer.x))
                    && pointer.y >= rect.top()
                    && pointer.y <= rect.bottom()
            })
            && geom.max_scroll > 0.0;
        if can_auto_scroll && let Some(pointer) = pointer {
            let speed = timeline_auto_scroll_speed(pointer.x, track_left, track_w);
            if speed != 0.0 {
                let dt = ui.input(|input| input.stable_dt).clamp(1.0 / 240.0, 0.05);
                // Don't clamp to the current max here: an extending trim grows the
                // timeline this frame, and clamping first would stall at the old end.
                let next = (self.editor.timeline_scroll + speed * dt).max(0.0);
                if (next - self.editor.timeline_scroll).abs() > 0.001 {
                    self.editor.timeline_scroll = next;
                }
                ui.ctx().request_repaint();
            }
        }

        if primary_down
            && let Some(pointer) = pointer
            && let Some(mut drag) = self.editor.timeline_drag
        {
            let mut drag_changed = false;
            match &mut drag {
                TimelineDrag::Scrub { .. } => {
                    let time = timeline_time_at(
                        pointer.x,
                        track_left,
                        pps,
                        self.editor.timeline_scroll,
                        total,
                    );
                    self.set_editor_playhead(time);
                }
                TimelineDrag::ClipMove { start_x, moved, .. } => {
                    if (pointer.x - *start_x).abs() > 5.0 {
                        *moved = true;
                    }
                }
                TimelineDrag::ClipTrimIn {
                    index,
                    start_x,
                    start_scroll,
                    origin,
                    pps,
                } => {
                    if let Some(clip) = self.editor.clips.get_mut(*index) {
                        let delta = timeline_drag_delta(
                            pointer.x,
                            *start_x,
                            *start_scroll,
                            self.editor.timeline_scroll,
                            *pps,
                        );
                        let old_in = clip.in_point;
                        clip.set_in_point(*origin + delta * clip.speed_factor());
                        if (clip.in_point - old_in).abs() > 1e-9 {
                            drag_changed = true;
                        }
                        let new_total = editor::project_duration(&self.editor.clips);
                        self.editor.playhead = self.editor.playhead.clamp(0.0, new_total);
                        editor::clamp_overlays(&mut self.editor.overlays, new_total);
                        self.editor.last_export = None;
                    }
                }
                TimelineDrag::ClipTrimOut {
                    index,
                    start_x,
                    start_scroll,
                    origin,
                    pps,
                } => {
                    if let Some(clip) = self.editor.clips.get_mut(*index) {
                        let delta = timeline_drag_delta(
                            pointer.x,
                            *start_x,
                            *start_scroll,
                            self.editor.timeline_scroll,
                            *pps,
                        );
                        let old_out = clip.out_point;
                        clip.set_out_point(*origin + delta * clip.speed_factor());
                        if (clip.out_point - old_out).abs() > 1e-9 {
                            drag_changed = true;
                        }
                        let new_total = editor::project_duration(&self.editor.clips);
                        self.editor.playhead = self.editor.playhead.clamp(0.0, new_total);
                        editor::clamp_overlays(&mut self.editor.overlays, new_total);
                        self.editor.last_export = None;
                    }
                }
                TimelineDrag::OverlayMove {
                    index,
                    start_x,
                    start_scroll,
                    origin,
                    pps,
                } => {
                    if let Some(overlay) = self.editor.overlays.get_mut(*index) {
                        let delta = timeline_drag_delta(
                            pointer.x,
                            *start_x,
                            *start_scroll,
                            self.editor.timeline_scroll,
                            *pps,
                        );
                        let max_start = (total - overlay.duration).max(0.0);
                        let old_start = overlay.start;
                        overlay.start = (*origin + delta).clamp(0.0, max_start);
                        if (overlay.start - old_start).abs() > 1e-9 {
                            drag_changed = true;
                        }
                        self.editor.last_export = None;
                    }
                }
                TimelineDrag::OverlayTrimStart {
                    index,
                    start_x,
                    start_scroll,
                    origin_start,
                    origin_end,
                    pps,
                } => {
                    if let Some(overlay) = self.editor.overlays.get_mut(*index) {
                        let delta = timeline_drag_delta(
                            pointer.x,
                            *start_x,
                            *start_scroll,
                            self.editor.timeline_scroll,
                            *pps,
                        );
                        let new_start = (*origin_start + delta)
                            .clamp(0.0, (*origin_end - editor::MIN_OVERLAY_DURATION).max(0.0));
                        let old_start = overlay.start;
                        let old_duration = overlay.duration;
                        overlay.start = new_start;
                        overlay.duration = (*origin_end - new_start).max(0.01);
                        if (overlay.start - old_start).abs() > 1e-9
                            || (overlay.duration - old_duration).abs() > 1e-9
                        {
                            drag_changed = true;
                        }
                        self.editor.last_export = None;
                    }
                }
                TimelineDrag::OverlayTrimEnd {
                    index,
                    start_x,
                    start_scroll,
                    origin_duration,
                    pps,
                } => {
                    if let Some(overlay) = self.editor.overlays.get_mut(*index) {
                        let delta = timeline_drag_delta(
                            pointer.x,
                            *start_x,
                            *start_scroll,
                            self.editor.timeline_scroll,
                            *pps,
                        );
                        let max_duration = (total - overlay.start).max(0.01);
                        let min_duration = editor::MIN_OVERLAY_DURATION.min(max_duration);
                        let old_duration = overlay.duration;
                        overlay.duration =
                            (*origin_duration + delta).clamp(min_duration, max_duration);
                        if (overlay.duration - old_duration).abs() > 1e-9 {
                            drag_changed = true;
                        }
                        self.editor.last_export = None;
                    }
                }
                TimelineDrag::Scrollbar { grab } => {
                    let thumb_width = geom.scrollbar_thumb().width();
                    let travel = (geom.scrollbar.width() - thumb_width).max(1.0);
                    let thumb_left = (pointer.x - *grab - geom.scrollbar.left()).clamp(0.0, travel);
                    self.editor.timeline_scroll = (thumb_left / travel) * geom.max_scroll;
                }
            }
            if drag_changed {
                self.editor.mark_pending_undo_dirty();
            }
            self.editor.timeline_drag = Some(drag);
            self.editor.preview_scrubbing = matches!(drag, TimelineDrag::Scrub { .. });
        }

        let mut release_pps_anchor: Option<(f64, f32, f32)> = None;
        if (primary_released || !primary_down)
            && let Some(drag) = self.editor.timeline_drag.take()
        {
            if let Some(old_pps) = drag.locked_pps()
                && let Some(pointer) = pointer
            {
                release_pps_anchor = Some((geom.time_for(pointer.x), pointer.x, old_pps));
            }
            if let TimelineDrag::ClipMove {
                index, moved: true, ..
            } = drag
                && let Some(pointer) = pointer
            {
                let target = clip_drop_index(&self.editor.clips, index, geom.time_for(pointer.x));
                if target != index {
                    self.editor.mark_pending_undo_dirty();
                    editor::move_clip(&mut self.editor.clips, index, target);
                    self.editor.selected_clip = Some(target);
                    self.editor.last_export = None;
                }
            }
            self.editor.preview_scrubbing = false;
            self.editor.finish_undo_gesture();
            if matches!(drag, TimelineDrag::Scrub { .. }) {
                self.editor.preview_last_scrub = Some(Instant::now());
            }
        }

        let total = editor::project_duration(&self.editor.clips);
        if let Some((anchor_time, pointer_x, old_pps)) = release_pps_anchor {
            let new_pps = timeline_effective_pps(self.editor.timeline_pps, total, track_w, None);
            if (new_pps - old_pps).abs() > 0.01 {
                self.editor.timeline_scroll =
                    timeline_scroll_preserving_time(anchor_time, pointer_x, track_left, new_pps);
            }
        }
        let rows = overlay_rows(&self.editor.overlays);
        let locked_pps = self.editor.timeline_drag.and_then(TimelineDrag::locked_pps);
        let pps = timeline_effective_pps(self.editor.timeline_pps, total, track_w, locked_pps);
        let (_, max_scroll) = timeline_scroll_limits(total, pps, track_w);
        self.editor.timeline_scroll = self.editor.timeline_scroll.clamp(0.0, max_scroll);
        let scroll = self.editor.timeline_scroll;
        let geom = TimelineGeometry::new(
            rect,
            track_left,
            track_w,
            total,
            pps,
            scroll,
            &self.editor.clips,
            &self.editor.overlays,
            &rows,
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, card_bg(dark));
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0, border(dark)),
            StrokeKind::Inside,
        );
        let track_view = egui::Rect::from_min_max(
            egui::pos2(track_left, rect.top()),
            egui::pos2(track_left + track_w, rect.bottom()),
        );
        let track_painter = painter.with_clip_rect(track_view);

        let lane_bg = hover_bg(dark);
        track_painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(track_left, geom.video.top()),
                egui::pos2(track_left + track_w, geom.video.bottom()),
            ),
            CornerRadius::ZERO,
            lane_bg,
        );
        for lane in &geom.overlay_lanes {
            track_painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(track_left, lane.top()),
                    egui::pos2(track_left + track_w, lane.bottom()),
                ),
                CornerRadius::ZERO,
                lane_bg,
            );
        }

        let label_font = FontId::monospace(10.0);
        for (label, y) in [
            ("timeline", geom.ruler.center().y),
            ("video", geom.video.center().y),
        ] {
            painter.text(
                egui::pos2(rect.left() + 8.0, y),
                Align2::LEFT_CENTER,
                label,
                label_font.clone(),
                muted_text(dark),
            );
        }
        for (row, lane) in geom.overlay_lanes.iter().enumerate() {
            if row == 0 {
                painter.text(
                    egui::pos2(rect.left() + 8.0, lane.center().y),
                    Align2::LEFT_CENTER,
                    "overlay",
                    label_font.clone(),
                    muted_text(dark),
                );
            }
        }

        if total > 0.0 {
            let visible_start = (self.editor.timeline_scroll / pps.max(1e-4)) as f64;
            let visible_end = ((self.editor.timeline_scroll + track_w) / pps.max(1e-4)) as f64;
            let step = timeline_tick_step((visible_end - visible_start).max(0.01));
            let start_tick = (visible_start / step).floor() * step;
            let mut tick = start_tick.max(0.0);
            while tick <= visible_end + step * 0.25 {
                let x = geom.x_for(tick);
                track_painter.line_segment(
                    [
                        egui::pos2(x, geom.ruler.bottom() - 5.0),
                        egui::pos2(x, geom.ruler.bottom()),
                    ],
                    Stroke::new(1.0, border_strong(dark)),
                );
                if x >= track_left - 1.0 && x < track_left + track_w - 30.0 {
                    track_painter.text(
                        egui::pos2(x + 3.0, geom.ruler.top()),
                        Align2::LEFT_TOP,
                        format_editor_tick(tick, step),
                        FontId::monospace(9.0),
                        faint_text(dark),
                    );
                }
                tick += step;
            }
        }

        for (index, clip) in self.editor.clips.iter().enumerate() {
            let Some(crect) = geom.clip_rects.get(index).copied() else {
                continue;
            };
            let selected =
                self.editor.selected_overlay.is_none() && self.editor.selected_clip == Some(index);
            let fill = if selected {
                accent_soft(dark)
            } else if index % 2 == 0 {
                card_bg(dark)
            } else {
                hover_bg(dark)
            };
            track_painter.rect_filled(crect, CornerRadius::ZERO, fill);
            track_painter.rect_stroke(
                crect,
                CornerRadius::ZERO,
                Stroke::new(
                    1.0,
                    if selected {
                        accent_fill(dark)
                    } else {
                        border_strong(dark)
                    },
                ),
                StrokeKind::Inside,
            );
            let handle_color = if selected {
                accent_fill(dark)
            } else {
                border_strong(dark)
            };
            track_painter.rect_filled(
                egui::Rect::from_min_size(crect.left_top(), Vec2::new(3.0, crect.height())),
                CornerRadius::ZERO,
                handle_color,
            );
            track_painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(crect.right() - 3.0, crect.top()),
                    Vec2::new(3.0, crect.height()),
                ),
                CornerRadius::ZERO,
                handle_color,
            );
            let clip_painter = track_painter.with_clip_rect(crect.intersect(track_view));
            let label_left = crect.left().max(track_left);
            let visible_width = (crect.right().min(track_left + track_w) - label_left).max(0.0);
            let max_chars = ((visible_width - 12.0) / 6.0).max(0.0) as usize;
            if max_chars >= 3 {
                let title = truncate_label(
                    &format!("{}. {}", index + 1, clip.info.file_name()),
                    max_chars,
                );
                clip_painter.text(
                    egui::pos2(label_left + 7.0, crect.top() + 6.0),
                    Align2::LEFT_TOP,
                    title,
                    FontId::monospace(10.0),
                    text_primary(dark),
                );
                if crect.height() >= 32.0 && visible_width > 42.0 {
                    let mut detail = format_editor_time(clip.duration());
                    let speed = clip.speed_factor();
                    if (speed - 1.0).abs() > 0.005 && visible_width > 84.0 {
                        detail.push_str(&format!(" · {}", format_speed_label(speed)));
                    }
                    if clip.smooth_motion && visible_width > 148.0 {
                        detail.push_str(&format!(" · {}fps", clip.target_fps()));
                    }
                    clip_painter.text(
                        egui::pos2(label_left + 7.0, crect.top() + 21.0),
                        Align2::LEFT_TOP,
                        detail,
                        FontId::monospace(9.5),
                        muted_text(dark),
                    );
                }
            }
        }

        for (index, overlay) in self.editor.overlays.iter().enumerate() {
            let Some(orect) = geom.overlay_rects.get(index).copied() else {
                continue;
            };
            let selected = self.editor.selected_overlay == Some(index);
            let is_text = matches!(overlay.kind, editor::OverlayKind::Text { .. });
            let fill = if selected {
                accent_soft(dark)
            } else if is_text {
                warn_soft(dark)
            } else {
                hover_bg(dark)
            };
            track_painter.rect_filled(orect, CornerRadius::ZERO, fill);
            track_painter.rect_stroke(
                orect,
                CornerRadius::ZERO,
                Stroke::new(
                    1.0,
                    if selected {
                        accent_fill(dark)
                    } else if is_text {
                        warn_border(dark)
                    } else {
                        border_strong(dark)
                    },
                ),
                StrokeKind::Inside,
            );
            let handle_color = if selected {
                accent_fill(dark)
            } else if is_text {
                warn_color(dark)
            } else {
                border_strong(dark)
            };
            track_painter.rect_filled(
                egui::Rect::from_min_size(orect.left_top(), Vec2::new(4.0, orect.height())),
                CornerRadius::ZERO,
                handle_color,
            );
            track_painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(orect.right() - 4.0, orect.top()),
                    Vec2::new(4.0, orect.height()),
                ),
                CornerRadius::ZERO,
                handle_color,
            );
            let overlay_painter = track_painter.with_clip_rect(orect.intersect(track_view));
            let label_left = orect.left().max(track_left);
            let visible_width = (orect.right().min(track_left + track_w) - label_left).max(0.0);
            let max_chars = ((visible_width - 14.0) / 6.0).max(0.0) as usize;
            if max_chars >= 4 {
                let label = match &overlay.kind {
                    editor::OverlayKind::Box { .. } => {
                        format!("box {}", format_editor_time(overlay.duration))
                    }
                    editor::OverlayKind::Text { text, .. } => {
                        format!("text \"{}\"", text.trim())
                    }
                };
                overlay_painter.text(
                    egui::pos2(label_left + 8.0, orect.center().y),
                    Align2::LEFT_CENTER,
                    truncate_label(&label, max_chars),
                    FontId::monospace(9.5),
                    text_primary(dark),
                );
            }
        }

        if let Some(pointer) = pointer
            && matches!(
                self.editor.timeline_drag,
                Some(TimelineDrag::ClipMove { moved: true, .. })
            )
        {
            let marker_x = pointer.x.clamp(track_left, track_left + track_w);
            track_painter.line_segment(
                [
                    egui::pos2(marker_x, geom.video.top()),
                    egui::pos2(marker_x, geom.video.bottom()),
                ],
                Stroke::new(2.0, accent_fill(dark)),
            );
        }

        let playhead_x = geom.x_for(self.editor.playhead);
        let playhead_top = geom.ruler.top();
        let playhead_bottom = geom
            .overlay_lanes
            .last()
            .map_or(geom.video.bottom(), |lane| lane.bottom());
        track_painter.line_segment(
            [
                egui::pos2(playhead_x, playhead_top),
                egui::pos2(playhead_x, playhead_bottom),
            ],
            Stroke::new(1.5, accent_fill(dark)),
        );
        track_painter.rect_filled(
            egui::Rect::from_center_size(
                egui::pos2(playhead_x, playhead_top + 2.0),
                Vec2::new(8.0, 10.0),
            ),
            CornerRadius::ZERO,
            accent_fill(dark),
        );

        painter.rect_filled(geom.scrollbar, CornerRadius::ZERO, hover_bg(dark));
        painter.rect_stroke(
            geom.scrollbar,
            CornerRadius::ZERO,
            Stroke::new(1.0, border(dark)),
            StrokeKind::Inside,
        );
        let scrollbar_thumb = geom.scrollbar_thumb();
        let thumb_color = if matches!(
            self.editor.timeline_drag,
            Some(TimelineDrag::Scrollbar { .. })
        ) {
            accent_fill(dark)
        } else if geom.max_scroll > 0.0 {
            accent_border(dark)
        } else {
            border_strong(dark)
        };
        painter.rect_filled(scrollbar_thumb, CornerRadius::ZERO, thumb_color);

        let timeline_cursor = if let Some(drag) = self.editor.timeline_drag {
            Some(match drag {
                TimelineDrag::ClipMove { .. } | TimelineDrag::OverlayMove { .. } => {
                    CursorIcon::Grabbing
                }
                TimelineDrag::Scrollbar { .. } => CursorIcon::Grabbing,
                TimelineDrag::ClipTrimIn { .. }
                | TimelineDrag::ClipTrimOut { .. }
                | TimelineDrag::OverlayTrimStart { .. }
                | TimelineDrag::OverlayTrimEnd { .. }
                | TimelineDrag::Scrub { .. } => CursorIcon::ResizeHorizontal,
            })
        } else if let Some(pointer) =
            pointer.filter(|pointer| response.contains_pointer() && rect.contains(*pointer))
        {
            if geom.scrollbar_hit().contains(pointer) {
                (geom.max_scroll > 0.0).then_some(CursorIcon::Grab)
            } else if geom.ruler.contains(pointer) {
                Some(CursorIcon::ResizeHorizontal)
            } else if pointer.x >= track_left {
                let mut cursor = None;
                for orect in geom.overlay_rects.iter().rev() {
                    if orect.contains(pointer) {
                        let dl = (pointer.x - orect.left()).abs();
                        let dr = (orect.right() - pointer.x).abs();
                        cursor = Some(if (dl <= 5.0 && dl <= dr) || dr <= 5.0 {
                            CursorIcon::ResizeHorizontal
                        } else {
                            CursorIcon::Grab
                        });
                        break;
                    }
                }
                if cursor.is_none() && geom.video.contains(pointer) {
                    for crect in geom.clip_rects.iter().rev() {
                        if crect.contains(pointer) {
                            let dl = (pointer.x - crect.left()).abs();
                            let dr = (crect.right() - pointer.x).abs();
                            cursor = Some(if (dl <= 6.0 && dl <= dr) || dr <= 6.0 {
                                CursorIcon::ResizeHorizontal
                            } else {
                                CursorIcon::Grab
                            });
                            break;
                        }
                    }
                }
                if cursor.is_none() && !geom.video.contains(pointer) {
                    cursor = Some(CursorIcon::ResizeHorizontal);
                }
                cursor
            } else {
                None
            }
        } else {
            None
        };
        if let Some(cursor) = timeline_cursor {
            ui.ctx().set_cursor_icon(cursor);
        }

        response.context_menu(|ui| match self.editor.context_target {
            Some(ContextTarget::Clip(index)) if index < self.editor.clips.len() => {
                let can_cut = editor::can_cut_clip(&self.editor.clips, index, self.editor.playhead);
                let cut = egui::Button::new(RichText::new("cut at playhead  (X)").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add_enabled(can_cut, cut).clicked() {
                    self.cut_editor_clip();
                    self.editor.context_target = None;
                    ui.close();
                }
                let duplicate = egui::Button::new(RichText::new("duplicate left  (d)").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add(duplicate).clicked() {
                    self.duplicate_editor_clip(index);
                    self.editor.context_target = None;
                    ui.close();
                }
                let remove = egui::Button::new(RichText::new("remove  (D)").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add(remove).clicked() {
                    self.remove_editor_clip(index);
                    self.editor.context_target = None;
                    ui.close();
                }
            }
            Some(ContextTarget::Overlay(index)) if index < self.editor.overlays.len() => {
                let count = self.editor.overlays.len();
                let up = egui::Button::new(RichText::new("move up").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add_enabled(index + 1 < count, up).clicked() {
                    self.move_editor_overlay(index, true);
                    self.editor.context_target = None;
                    ui.close();
                }
                let down = egui::Button::new(RichText::new("move down").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add_enabled(index > 0, down).clicked() {
                    self.move_editor_overlay(index, false);
                    self.editor.context_target = None;
                    ui.close();
                }
                let remove = egui::Button::new(RichText::new("remove  (D)").size(11.5))
                    .corner_radius(CornerRadius::ZERO)
                    .min_size(Vec2::new(170.0, 26.0));
                if ui.add(remove).clicked() {
                    self.remove_editor_overlay(index);
                    self.editor.context_target = None;
                    ui.close();
                }
            }
            _ => {
                ui.label(
                    RichText::new("right-click a clip or overlay")
                        .size(11.0)
                        .color(muted_text(dark)),
                );
            }
        });
    }

    fn handle_dropped_file(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| {
                    let path = file.path();
                    (!path.as_os_str().is_empty()).then(|| path.to_path_buf())
                })
                .collect()
        });
        let Some(path) = dropped.first().cloned() else {
            return;
        };
        if self.section == Section::Editor && !self.editor.export_running {
            let videos: Vec<PathBuf> = dropped
                .into_iter()
                .filter(|path| has_video_extension(path))
                .collect();
            if !videos.is_empty() {
                self.add_editor_clips(videos);
                return;
            }
        }
        if has_video_extension(&path) {
            if self.video.dialog.is_none() && self.video.job.is_none() {
                self.section = Section::Video;
                self.load_video(path);
            }
        } else if self.image.dialog.is_none() && self.image.job.is_none() {
            self.section = Section::Image;
            self.load_image(path);
        }
    }

    fn image_page(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        if !self.ffmpeg.is_ready() {
            warn_banner(ui, ffmpeg::INSTALL_HINT, dark);
            ui.add_space(10.0);
        }
        if let Some(error) = self.image.import_error.clone() {
            warn_banner(ui, &error, dark);
            ui.add_space(10.0);
        }

        if let Some(info) = self.image.info.clone() {
            let mut removed = false;
            match image_info_card(ui, &info, dark) {
                InfoCardAction::Change => self.choose_image(),
                InfoCardAction::Remove => {
                    self.image = ImageState::new();
                    removed = true;
                }
                InfoCardAction::None => {}
            }
            if !removed {
                ui.add_space(10.0);
                let min = image::min_target_bytes(info.size_bytes);
                target_size_card(ui, &mut self.image.target, min, info.size_bytes, dark);
                ui.add_space(12.0);

                let width = ui.available_width();
                if primary_button(
                    ui,
                    RichText::new("export").size(13.0).color(on_accent(dark)),
                    dark,
                    self.ffmpeg.is_ready(),
                    Vec2::new(width, 36.0),
                )
                .clicked()
                {
                    let target = (self.image.target.target_bytes < info.size_bytes)
                        .then_some(self.image.target.target_bytes);
                    self.image.dialog = Some(ExportDialogState {
                        choice: ExportChoice::Direct,
                        format: default_export_format(info.format, target.is_some()),
                        target_bytes: target,
                        error: None,
                        smallest: None,
                        running: false,
                    });
                }

                if let Some(outcome) = &self.image.last_export {
                    ui.add_space(12.0);
                    export_success_card(ui, outcome, dark);
                }

                self.show_export_dialog(ui.ctx(), &info, dark);
            }
        } else {
            let dragging = ui.ctx().input(|input| !input.raw.hovered_files.is_empty());
            if media_drop_zone(
                ui,
                dark,
                dragging,
                "drop image here",
                "png · jpg · webp · gif · bmp · tiff",
            ) {
                self.choose_image();
            }
        }
    }

    fn video_page(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        if !self.ffmpeg.is_ready() {
            warn_banner(ui, ffmpeg::INSTALL_HINT, dark);
            ui.add_space(10.0);
        }
        if let Some(error) = self.video.import_error.clone() {
            warn_banner(ui, &error, dark);
            ui.add_space(10.0);
        }

        if let Some(info) = self.video.info.clone() {
            let mut removed = false;
            match video_info_card(ui, &info, dark) {
                InfoCardAction::Change => self.choose_video(),
                InfoCardAction::Remove => {
                    self.video = VideoState::new();
                    removed = true;
                }
                InfoCardAction::None => {}
            }
            if !removed {
                ui.add_space(10.0);
                let min = video::min_target_bytes(info.size_bytes);
                target_size_card(ui, &mut self.video.target, min, info.size_bytes, dark);
                ui.add_space(12.0);

                let width = ui.available_width();
                if primary_button(
                    ui,
                    RichText::new("export").size(13.0).color(on_accent(dark)),
                    dark,
                    self.ffmpeg.is_ready(),
                    Vec2::new(width, 36.0),
                )
                .clicked()
                {
                    let target = (self.video.target.target_bytes < info.size_bytes)
                        .then_some(self.video.target.target_bytes);
                    self.video.dialog = Some(VideoExportDialogState {
                        choice: video::ExportChoice::Direct,
                        format: default_video_format(info.original_format),
                        target_bytes: target,
                        error: None,
                        overshoot: None,
                        bitrate_budget_bytes: None,
                        running: false,
                        progress: None,
                        cancelling: false,
                    });
                }

                if let Some(outcome) = &self.video.last_export {
                    ui.add_space(12.0);
                    video_export_success_card(ui, outcome, dark);
                }

                self.show_video_export_dialog(ui.ctx(), &info, dark);
            }
        } else {
            let dragging = ui.ctx().input(|input| !input.raw.hovered_files.is_empty());
            if media_drop_zone(
                ui,
                dark,
                dragging,
                "drop video here",
                "mp4 · mkv · webm · mov · avi · flv",
            ) {
                self.choose_video();
            }
        }
    }

    fn show_video_export_dialog(&mut self, ctx: &egui::Context, info: &VideoInfo, dark: bool) {
        let Some(mut dialog) = self.video.dialog.take() else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::unique("video-export-dialog"))
            .frame(
                Frame::new()
                    .fill(card_bg(dark))
                    .stroke(Stroke::new(1.0, border_strong(dark)))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::same(18)),
            )
            .backdrop_color(Color32::from_black_alpha(if dark { 170 } else { 90 }))
            .show(ctx, |ui| {
                video_export_dialog_contents(ui, &mut dialog, info, dark)
            });

        let action = modal.inner;
        if dialog.running {
            if (action == DialogAction::Cancel || modal.should_close()) && !dialog.cancelling {
                if let Some(cancel) = &self.video.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                dialog.cancelling = true;
            }
            self.video.dialog = Some(dialog);
            return;
        }
        if action == DialogAction::Cancel || modal.should_close() {
            dialog.clear_result();
            self.video.dialog = None;
            return;
        }
        if action == DialogAction::AcceptOvershoot
            && let Some(overshoot) = dialog.overshoot.take()
        {
            let parent = overshoot
                .output
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok());
            if let Some(parent) = parent {
                let _ = persist_last_save_dir(&parent);
                self.last_save_dir = Some(parent);
            }
            self.video.last_export = Some(video::ExportOutcome {
                output: overshoot.output,
                size_bytes: overshoot.size_bytes,
                width: overshoot.width,
                height: overshoot.height,
                format: overshoot.format,
            });
            self.video.dialog = None;
            return;
        }
        if action == DialogAction::TryAgain
            && let Some(overshoot) = dialog.overshoot.take()
        {
            let _ = std::fs::remove_file(&overshoot.output);
            dialog.error = None;
            if let (Some(info), Some(target)) = (self.video.info.clone(), dialog.target_bytes) {
                let previous_budget = dialog.bitrate_budget_bytes.unwrap_or(target);
                let ratio = target as f64 / overshoot.size_bytes.max(1) as f64;
                let next_budget = ((previous_budget as f64 * ratio * 0.95).floor() as u64)
                    .clamp(1, previous_budget.saturating_sub(1).max(1));
                dialog.bitrate_budget_bytes = Some(next_budget);
                let request = video::ExportRequest {
                    info,
                    choice: dialog.choice,
                    target_bytes: dialog.target_bytes,
                    bitrate_budget_bytes: Some(next_budget),
                    format: dialog.format,
                    output: overshoot.output,
                };
                self.spawn_video_export(ctx, &mut dialog, request);
            }
            self.video.dialog = Some(dialog);
            return;
        }
        if action == DialogAction::Export {
            self.begin_video_export(ctx, &mut dialog);
        }
        self.video.dialog = Some(dialog);
    }

    fn begin_video_export(&mut self, ctx: &egui::Context, dialog: &mut VideoExportDialogState) {
        let Some(info) = self.video.info.clone() else {
            return;
        };
        dialog.clear_result();
        let suggested_name = video::suggested_output_name(
            &info,
            dialog.choice,
            dialog.format,
            dialog.target_bytes.is_some(),
        );
        let start_dir = self
            .last_save_dir
            .as_deref()
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
            .or_else(|| info.path.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = start_dir.join(suggested_name);
        match pick_video_save_file(&suggested, dialog.format) {
            Ok(Some(path)) => {
                let output = video::normalize_output_path(&path, dialog.format);
                let request = video::ExportRequest {
                    info,
                    choice: dialog.choice,
                    target_bytes: dialog.target_bytes,
                    bitrate_budget_bytes: None,
                    format: dialog.format,
                    output,
                };
                self.spawn_video_export(ctx, dialog, request);
            }
            Ok(None) => {}
            Err(error) => dialog.error = Some(error),
        }
    }

    fn spawn_video_export(
        &mut self,
        ctx: &egui::Context,
        dialog: &mut VideoExportDialogState,
        request: video::ExportRequest,
    ) {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.video.job = Some(receiver);
        self.video.cancel = Some(Arc::clone(&cancel));
        self.video.last_export = None;
        dialog.running = true;
        dialog.cancelling = false;
        dialog.progress = None;
        dialog.error = None;
        dialog.overshoot = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let result = video::export_video_with_progress(&request, &cancel, |progress| {
                let _ = progress_sender.send(VideoJobMessage::Progress(progress));
            });
            let message = match result {
                Ok(outcome) => VideoJobMessage::Finished(Ok(outcome)),
                Err(video::ExportStop::Failed(failure)) => VideoJobMessage::Finished(Err(failure)),
                Err(video::ExportStop::Cancelled) => VideoJobMessage::Cancelled,
            };
            let _ = sender.send(message);
            ctx.request_repaint();
        });
    }

    fn show_export_dialog(&mut self, ctx: &egui::Context, info: &ImageInfo, dark: bool) {
        let Some(mut dialog) = self.image.dialog.take() else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::unique("image-export-dialog"))
            .frame(
                Frame::new()
                    .fill(card_bg(dark))
                    .stroke(Stroke::new(1.0, border_strong(dark)))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::same(18)),
            )
            .backdrop_color(Color32::from_black_alpha(if dark { 170 } else { 90 }))
            .show(ctx, |ui| {
                export_dialog_contents(ui, &mut dialog, info, dark)
            });

        let action = modal.inner;
        if !dialog.running && (action == DialogAction::Cancel || modal.should_close()) {
            self.image.dialog = None;
            return;
        }
        if action == DialogAction::Export && !dialog.running {
            self.begin_export(ctx, &mut dialog);
        } else if action == DialogAction::SaveSmallest
            && !dialog.running
            && let Some(smallest) = dialog.smallest.clone()
        {
            dialog.format = smallest.format;
            dialog.target_bytes = Some(smallest.size_bytes);
            dialog.error = None;
            dialog.smallest = None;
            self.begin_export(ctx, &mut dialog);
        }
        self.image.dialog = Some(dialog);
    }

    fn begin_export(&mut self, ctx: &egui::Context, dialog: &mut ExportDialogState) {
        let Some(info) = self.image.info.clone() else {
            return;
        };
        let suggested_name = image::suggested_output_name(
            &info,
            dialog.choice,
            dialog.format,
            dialog.target_bytes.is_some(),
        );
        let start_dir = self
            .last_save_dir
            .as_deref()
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
            .or_else(|| info.path.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = start_dir.join(suggested_name);
        match pick_save_file(&suggested, dialog.format) {
            Ok(Some(path)) => {
                let output = image::normalize_output_path(&path, dialog.format);
                let request = ExportRequest {
                    info,
                    choice: dialog.choice,
                    target_bytes: dialog.target_bytes,
                    format: dialog.format,
                    output,
                };
                let (sender, receiver) = mpsc::channel();
                self.image.job = Some(receiver);
                self.image.last_export = None;
                dialog.running = true;
                dialog.error = None;
                dialog.smallest = None;
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let result = image::export_image(&request);
                    let _ = sender.send(result);
                    ctx.request_repaint();
                });
            }
            Ok(None) => {}
            Err(error) => dialog.error = Some(error),
        }
    }
}

impl eframe::App for LazyMediaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.section != Section::Editor && self.editor.playing {
            self.stop_editor_playback();
        }
        self.sync_theme(ui.ctx());
        self.poll_update(ui.ctx());
        self.poll_image_job(ui.ctx());
        self.poll_video_job(ui.ctx());
        self.poll_editor_jobs(ui.ctx());
        self.handle_dropped_file(ui.ctx());
        self.sidebar(ui);

        let dark = ui.visuals().dark_mode;
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(page_bg(dark))
                    .inner_margin(Margin::symmetric(28, 20)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.section {
                        Section::Home => self.home_page(ui),
                        Section::Image => self.image_page(ui),
                        Section::Video => self.video_page(ui),
                        Section::Editor => self.editor_page(ui),
                    });
            });
    }
}

/// Run every text family on the monospace face so the whole app reads like a terminal.
fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.retain(|name| name != "Hack");
        family.insert(0, "Hack".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn theme_preference(theme: egui::Theme) -> egui::ThemePreference {
    match theme {
        egui::Theme::Dark => egui::ThemePreference::Dark,
        egui::Theme::Light => egui::ThemePreference::Light,
    }
}

fn query_system_theme() -> Option<egui::Theme> {
    let output = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "color-scheme",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_color_scheme(&String::from_utf8_lossy(&output.stdout))
}

/// Parse the `<uint32 N>` value of the portal's `color-scheme` setting; 1 = dark, 2 = light.
fn parse_color_scheme(text: &str) -> Option<egui::Theme> {
    let rest = text.split_once("uint32 ")?.1;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    match digits.parse::<u32>().ok()? {
        1 => Some(egui::Theme::Dark),
        2 => Some(egui::Theme::Light),
        _ => None,
    }
}

/// Poll the XDG desktop portal because winit does not emit theme changes on Linux.
fn spawn_system_theme_watcher(ctx: egui::Context, shared: Arc<Mutex<Option<egui::Theme>>>) {
    let _ = std::thread::Builder::new()
        .name("system-theme".to_owned())
        .spawn(move || {
            if Command::new("gdbus")
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_err()
            {
                return;
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let Some(theme) = query_system_theme() else {
                    continue;
                };
                let changed = shared
                    .lock()
                    .map(|mut current| {
                        let changed = *current != Some(theme);
                        *current = Some(theme);
                        changed
                    })
                    .unwrap_or(false);
                if changed {
                    ctx.request_repaint();
                }
            }
        });
}

/// Brand tile: a sharp accent block with a `>_` prompt.
fn brand_mark(ui: &mut egui::Ui, dark: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, accent_fill(dark));
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        ">_",
        FontId::monospace(12.0),
        on_accent(dark),
    );
}

/// One clickable sidebar row. Returns `true` when clicked.
fn nav_item(ui: &mut egui::Ui, section: Section, selected: bool, dark: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());

    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, accent_soft(dark));
        let bar = egui::Rect::from_min_size(rect.left_top(), Vec2::new(2.0, rect.height()));
        ui.painter()
            .rect_filled(bar, CornerRadius::ZERO, accent_fill(dark));
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, hover_bg(dark));
    }

    let glyph_color = if selected {
        accent_text(dark)
    } else {
        muted_text(dark)
    };
    let title_color = if selected || response.hovered() {
        text_primary(dark)
    } else {
        muted_text(dark)
    };
    let painter = ui.painter();
    if section == Section::Home {
        painter.text(
            egui::pos2(rect.left() + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            section.glyph(),
            FontId::monospace(11.0),
            glyph_color,
        );
    }
    painter.text(
        egui::pos2(rect.left() + 46.0, rect.center().y),
        Align2::LEFT_CENTER,
        section.title(),
        FontId::monospace(13.0),
        title_color,
    );

    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn hline(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, color);
}

/// Navigation card for a tool section on the Home page. Returns `true` when opened.
fn section_card(ui: &mut egui::Ui, page: ToolPage, dark: bool) -> bool {
    let frame = Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(88.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("[{}]", page.glyph))
                        .size(11.0)
                        .color(accent_text(dark)),
                );
                ui.label(
                    RichText::new(page.title)
                        .size(17.0)
                        .color(text_primary(dark)),
                );
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(page.tagline)
                    .size(12.0)
                    .color(muted_text(dark)),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("ready").size(10.5).color(faint_text(dark)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("open ->").size(11.0).color(accent_text(dark)));
                });
            });
        });

    let rect = frame.response.rect;
    let response = ui.interact(
        rect,
        ui.scope_id().with(("section-card", page.title)),
        Sense::click(),
    );
    if response.hovered() {
        let painter = ui.painter();
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0, accent_border(dark)),
            StrokeKind::Inside,
        );
        painter.rect_filled(
            egui::Rect::from_min_size(rect.left_top(), Vec2::new(2.0, rect.height())),
            CornerRadius::ZERO,
            accent_fill(dark),
        );
    }
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

const RUNTIME_RECHECK_FEEDBACK: Duration = Duration::from_secs(4);

fn runtime_recheck_message(ffmpeg: &FfmpegStatus) -> &'static str {
    match (ffmpeg.ffmpeg.is_some(), ffmpeg.ffprobe.is_some()) {
        (true, true) => "re-checked: ffmpeg and ffprobe ready",
        (true, false) => "re-checked: ffprobe missing",
        (false, true) => "re-checked: ffmpeg missing",
        (false, false) => "re-checked: ffmpeg and ffprobe missing",
    }
}

/// Home-page panel that reports whether ffmpeg and ffprobe are usable.
fn runtime_section(
    ui: &mut egui::Ui,
    ffmpeg: &mut FfmpegStatus,
    recheck_at: &mut Option<Instant>,
    dark: bool,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Runtime check")
                .size(15.0)
                .color(text_primary(dark)),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let button = egui::Button::new(RichText::new("re-check").size(11.5))
                .corner_radius(CornerRadius::ZERO);
            if ui
                .add(button)
                .on_hover_text("Look for ffmpeg and ffprobe on PATH again")
                .clicked()
            {
                *ffmpeg = FfmpegStatus::detect();
                *recheck_at = Some(Instant::now());
            }
            if let Some(at) = *recheck_at {
                if at.elapsed() < RUNTIME_RECHECK_FEEDBACK {
                    let ready = ffmpeg.is_ready();
                    ui.label(
                        RichText::new(runtime_recheck_message(ffmpeg))
                            .size(10.5)
                            .color(if ready {
                                ok_color(dark)
                            } else {
                                warn_color(dark)
                            }),
                    );
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                } else {
                    *recheck_at = None;
                }
            }
        });
    });
    ui.add_space(10.0);

    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            tool_row(ui, "ffmpeg", ffmpeg.ffmpeg.as_ref(), dark);
            ui.add_space(12.0);
            hline(ui, border(dark));
            ui.add_space(12.0);
            tool_row(ui, "ffprobe", ffmpeg.ffprobe.as_ref(), dark);

            if !ffmpeg.is_ready() {
                ui.add_space(12.0);
                Frame::new()
                    .fill(warn_soft(dark))
                    .stroke(Stroke::new(1.0, warn_border(dark)))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(ffmpeg::INSTALL_HINT)
                                .size(11.5)
                                .color(text_primary(dark)),
                        );
                    });
            }
        });
}

fn tool_row(ui: &mut egui::Ui, name: &str, info: Option<&ToolInfo>, dark: bool) {
    let found = info.is_some();
    let (tag, color) = if found {
        ("[ok]", ok_color(dark))
    } else {
        ("[--]", warn_color(dark))
    };

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.label(RichText::new(tag).size(11.0).color(color));
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(name).size(13.5).color(text_primary(dark)));
            match info {
                Some(info) => {
                    let detail = format!("{}  ·  {}", info.version, info.path.display());
                    ui.add(
                        egui::Label::new(RichText::new(&detail).size(11.0).color(muted_text(dark)))
                            .truncate(),
                    )
                    .on_hover_text(&detail);
                }
                None => {
                    ui.label(
                        RichText::new(format!("`{name}` was not found on PATH."))
                            .size(11.0)
                            .color(muted_text(dark)),
                    );
                }
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Editor page helpers
// ---------------------------------------------------------------------------

fn active_clip_at(clips: &[editor::Clip], time: f64) -> Option<(usize, f64)> {
    if clips.is_empty() {
        return None;
    }
    let mut cursor = 0.0;
    for (index, clip) in clips.iter().enumerate() {
        let duration = clip.duration();
        let end = cursor + duration;
        if time < end || index + 1 == clips.len() {
            return Some((index, (time - cursor).clamp(0.0, duration)));
        }
        cursor = end;
    }
    None
}

fn preview_request(clips: &[editor::Clip], playhead: f64) -> Option<PreviewRequest> {
    let (index, local) = active_clip_at(clips, playhead)?;
    let clip = clips[index].clone();
    let (width, height) = editor::project_dimensions(clips);
    let seek_ms = ((clip.in_point + local * clip.speed_factor()) * 1000.0).round() as i64;
    Some(PreviewRequest {
        key: PreviewKey {
            path: clip.info.path.clone(),
            seek_ms,
            width,
            height,
        },
        clip,
        local,
        width,
        height,
    })
}

fn overlay_rows(overlays: &[editor::Overlay]) -> Vec<usize> {
    // Higher indices draw on top in the preview and export, so assign them to
    // higher lanes (smaller row numbers) in the timeline too.
    let mut rows = vec![0usize; overlays.len()];
    for index in (0..overlays.len()).rev() {
        let start = overlays[index].start;
        let end = overlays[index].end();
        let mut row = 0usize;
        for later in (index + 1)..overlays.len() {
            let overlaps =
                start < overlays[later].end() - 1e-6 && overlays[later].start < end - 1e-6;
            if overlaps {
                row = row.max(rows[later] + 1);
            }
        }
        rows[index] = row;
    }
    rows
}

const TIMELINE_AUTO_SCROLL_EDGE: f32 = 44.0;
const TIMELINE_AUTO_SCROLL_SPEED: f32 = 1000.0;

fn timeline_end_padding(view_width: f32) -> f32 {
    (view_width * 0.25).clamp(120.0, 280.0)
}

fn timeline_scroll_limits(total: f64, pps: f32, view_width: f32) -> (f32, f32) {
    let view_width = view_width.max(1.0);
    let content_width =
        (total.max(0.0) as f32 * pps + timeline_end_padding(view_width)).max(view_width);
    let max_scroll = (content_width - view_width).max(0.0);
    (content_width, max_scroll)
}

fn timeline_effective_pps(
    timeline_pps: f32,
    total: f64,
    view_width: f32,
    locked_pps: Option<f32>,
) -> f32 {
    if let Some(pps) = locked_pps {
        return pps.max(1.0);
    }
    let fit_pps = if total > 0.0 {
        view_width.max(1.0) / total as f32
    } else {
        1.0
    };
    timeline_pps.max(fit_pps).max(1.0)
}

fn timeline_auto_scroll_speed(pointer_x: f32, track_left: f32, track_width: f32) -> f32 {
    let zone = TIMELINE_AUTO_SCROLL_EDGE.min(track_width * 0.25).max(1.0);
    let right = track_left + track_width;
    if pointer_x < track_left + zone {
        -(((track_left + zone - pointer_x) / zone).clamp(0.0, 1.0)) * TIMELINE_AUTO_SCROLL_SPEED
    } else if pointer_x > right - zone {
        (((pointer_x - (right - zone)) / zone).clamp(0.0, 1.0)) * TIMELINE_AUTO_SCROLL_SPEED
    } else {
        0.0
    }
}

fn timeline_drag_delta(
    pointer_x: f32,
    start_x: f32,
    start_scroll: f32,
    scroll: f32,
    pps: f32,
) -> f64 {
    f64::from((pointer_x - start_x + (scroll - start_scroll)) / pps.max(1.0))
}

fn timeline_time_at(x: f32, track_left: f32, pps: f32, scroll: f32, total: f64) -> f64 {
    (((x - track_left + scroll) / pps.max(1.0)) as f64).clamp(0.0, total)
}

fn timeline_scroll_preserving_time(
    anchor_time: f64,
    pointer_x: f32,
    track_left: f32,
    pps: f32,
) -> f32 {
    (track_left + anchor_time.max(0.0) as f32 * pps - pointer_x).max(0.0)
}

struct TimelineGeometry {
    ruler: egui::Rect,
    video: egui::Rect,
    overlay_lanes: Vec<egui::Rect>,
    scrollbar: egui::Rect,
    clip_rects: Vec<egui::Rect>,
    overlay_rects: Vec<egui::Rect>,
    timeline_left: f32,
    total: f64,
    pps: f32,
    scroll: f32,
    viewport_width: f32,
    content_width: f32,
    max_scroll: f32,
}

impl TimelineGeometry {
    #[allow(clippy::too_many_arguments)]
    fn new(
        rect: egui::Rect,
        track_left: f32,
        track_w: f32,
        total: f64,
        pps: f32,
        scroll: f32,
        clips: &[editor::Clip],
        overlays: &[editor::Overlay],
        rows: &[usize],
    ) -> Self {
        let right = track_left + track_w;
        let ruler = egui::Rect::from_min_max(
            egui::pos2(track_left, rect.top() + 4.0),
            egui::pos2(right, rect.top() + 22.0),
        );
        let video = egui::Rect::from_min_max(
            egui::pos2(track_left, rect.top() + 26.0),
            egui::pos2(right, rect.top() + 68.0),
        );
        let row_count = rows.iter().copied().max().map_or(1, |row| row + 1);
        let overlay_lanes: Vec<egui::Rect> = (0..row_count)
            .map(|row| {
                let top = rect.top() + 72.0 + row as f32 * 24.0;
                egui::Rect::from_min_max(egui::pos2(track_left, top), egui::pos2(right, top + 20.0))
            })
            .collect();
        let scrollbar_top = rect.top() + 72.0 + row_count as f32 * 24.0 + 2.0;
        let scrollbar = egui::Rect::from_min_max(
            egui::pos2(track_left, scrollbar_top),
            egui::pos2(right, scrollbar_top + 10.0),
        );
        let (content_width, max_scroll) = timeline_scroll_limits(total, pps, track_w);
        let scroll = scroll.clamp(0.0, max_scroll);
        let x_for = |t: f64| track_left + (t.max(0.0) as f32 * pps) - scroll;
        let starts = editor::clip_starts(clips);
        let clip_rects: Vec<egui::Rect> = clips
            .iter()
            .zip(starts)
            .map(|(clip, start)| {
                let x0 = x_for(start);
                let x1 = x_for(start + clip.duration()).max(x0 + 2.0);
                egui::Rect::from_min_max(
                    egui::pos2(x0, video.top()),
                    egui::pos2(x1, video.bottom()),
                )
            })
            .collect();
        let overlay_rects: Vec<egui::Rect> = overlays
            .iter()
            .enumerate()
            .map(|(index, overlay)| {
                let row = rows.get(index).copied().unwrap_or(0);
                let lane = overlay_lanes.get(row).copied().unwrap_or(overlay_lanes[0]);
                let x0 = x_for(overlay.start);
                let x1 = x_for(overlay.end()).max(x0 + 2.0);
                egui::Rect::from_min_max(
                    egui::pos2(x0, lane.top() + 1.0),
                    egui::pos2(x1, lane.bottom() - 1.0),
                )
            })
            .collect();
        Self {
            ruler,
            video,
            overlay_lanes,
            scrollbar,
            clip_rects,
            overlay_rects,
            timeline_left: track_left,
            total,
            pps,
            scroll,
            viewport_width: track_w,
            content_width,
            max_scroll,
        }
    }

    fn x_for(&self, t: f64) -> f32 {
        self.timeline_left + (t.max(0.0) as f32 * self.pps) - self.scroll
    }

    fn time_for(&self, x: f32) -> f64 {
        timeline_time_at(x, self.timeline_left, self.pps, self.scroll, self.total)
    }

    fn scrollbar_thumb(&self) -> egui::Rect {
        let track = self.scrollbar;
        let thumb_width = if self.content_width > self.viewport_width {
            (track.width() * (self.viewport_width / self.content_width)).clamp(24.0, track.width())
        } else {
            track.width()
        };
        let travel = (track.width() - thumb_width).max(0.0);
        let frac = if self.max_scroll > 0.0 {
            (self.scroll / self.max_scroll).clamp(0.0, 1.0)
        } else {
            0.0
        };
        egui::Rect::from_min_size(
            egui::pos2(track.left() + frac * travel, track.top()),
            Vec2::new(thumb_width, track.height()),
        )
    }

    fn scrollbar_hit(&self) -> egui::Rect {
        egui::Rect::from_min_max(
            egui::pos2(self.scrollbar.left(), self.scrollbar.top() - 4.0),
            egui::pos2(self.scrollbar.right(), self.scrollbar.bottom() + 4.0),
        )
    }
}

struct TextOverlayLayout {
    lines: Vec<String>,
    font_px: f32,
    line_height: f32,
    box_width: f32,
    box_height: f32,
}

fn text_overlay_layout(
    text: &str,
    size: f32,
    width: f32,
    wrap: bool,
    canvas: egui::Rect,
) -> TextOverlayLayout {
    let font_px = (size * canvas.height()).max(6.0);
    let lines = if wrap {
        let box_width_px = (width * canvas.width()).max(1.0);
        editor::wrap_text_to_box(text, box_width_px, font_px)
    } else {
        editor::plain_text_lines(text)
    };
    let line_height = font_px * editor::TEXT_LINE_HEIGHT_RATIO;
    let max_chars = lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    let measured_width = max_chars as f32 * font_px * editor::TEXT_CHAR_WIDTH_RATIO;
    let box_width = if wrap {
        (width * canvas.width()).max(2.0)
    } else {
        measured_width.max(font_px * 0.8).max(2.0)
    };
    let box_height = (lines.len().max(1) as f32 * line_height).max(2.0);
    TextOverlayLayout {
        lines,
        font_px,
        line_height,
        box_width,
        box_height,
    }
}

fn overlay_bounds(overlay: &editor::Overlay, canvas: egui::Rect) -> egui::Rect {
    match &overlay.kind {
        editor::OverlayKind::Box {
            x,
            y,
            width,
            height,
        } => egui::Rect::from_min_size(
            egui::pos2(
                canvas.left() + x * canvas.width(),
                canvas.top() + y * canvas.height(),
            ),
            Vec2::new(
                (width * canvas.width()).max(2.0),
                (height * canvas.height()).max(2.0),
            ),
        ),
        editor::OverlayKind::Text {
            text,
            x,
            y,
            size,
            width,
            wrap,
        } => {
            let layout = text_overlay_layout(text, *size, *width, *wrap, canvas);
            egui::Rect::from_min_size(
                egui::pos2(
                    canvas.left() + x * canvas.width(),
                    canvas.top() + y * canvas.height(),
                ),
                Vec2::new(layout.box_width, layout.box_height),
            )
        }
    }
}

fn overlay_handle_rect(bounds: egui::Rect) -> egui::Rect {
    egui::Rect::from_center_size(bounds.right_bottom(), Vec2::splat(12.0))
}

fn overlay_handle_hit_rect(bounds: egui::Rect) -> egui::Rect {
    egui::Rect::from_center_size(bounds.right_bottom(), Vec2::splat(24.0))
}

fn preview_overlay_hit(
    overlays: &[editor::Overlay],
    selected_overlay: Option<usize>,
    playhead: f64,
    canvas: egui::Rect,
    pointer: egui::Pos2,
) -> Option<(usize, PreviewDragKind)> {
    if let Some(index) = selected_overlay
        && let Some(overlay) = overlays.get(index)
        && overlay.active_at(playhead)
    {
        let bounds = overlay_bounds(overlay, canvas);
        if overlay_handle_hit_rect(bounds).contains(pointer) {
            let kind = match overlay.kind {
                editor::OverlayKind::Box { .. } => PreviewDragKind::ResizeBox,
                editor::OverlayKind::Text { .. } => PreviewDragKind::ResizeText,
            };
            return Some((index, kind));
        }
    }
    if !canvas.contains(pointer) {
        return None;
    }
    for index in (0..overlays.len()).rev() {
        let overlay = &overlays[index];
        if !overlay.active_at(playhead) {
            continue;
        }
        if overlay_bounds(overlay, canvas).contains(pointer) {
            let kind = match overlay.kind {
                editor::OverlayKind::Box { .. } => PreviewDragKind::MoveBox,
                editor::OverlayKind::Text { .. } => PreviewDragKind::MoveText,
            };
            return Some((index, kind));
        }
    }
    None
}

fn clip_drop_index(clips: &[editor::Clip], dragged: usize, pointer_time: f64) -> usize {
    if clips.len() <= 1 {
        return 0;
    }
    let starts = editor::clip_starts(clips);
    let mut target = 0;
    for (index, clip) in clips.iter().enumerate() {
        if index == dragged {
            continue;
        }
        let midpoint = starts[index] + clip.duration() * 0.5;
        if pointer_time > midpoint {
            target += 1;
        }
    }
    target.min(clips.len() - 1)
}

fn format_source_fps(fps: f64) -> String {
    if !fps.is_finite() || fps <= 0.0 {
        return "30".to_owned();
    }
    if (fps - fps.round()).abs() < 0.005 {
        format!("{fps:.0}")
    } else {
        format!("{fps:.2}")
    }
}

fn format_speed_label(speed: f64) -> String {
    let text = format!("{speed:.2}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}x")
}

fn format_editor_time(seconds: f64) -> String {
    let seconds = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    };
    let total_tenths = (seconds * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_seconds = total_tenths / 10;
    let secs = total_seconds % 60;
    let mins = (total_seconds / 60) % 60;
    let hours = total_seconds / 3600;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}.{tenths}")
    } else {
        format!("{mins}:{secs:02}.{tenths}")
    }
}

fn format_editor_tick(seconds: f64, step: f64) -> String {
    if step < 1.0 {
        format!("{seconds:.1}s")
    } else {
        let total_seconds = seconds.round() as u64;
        let mins = total_seconds / 60;
        let secs = total_seconds % 60;
        if mins > 0 {
            format!("{mins}:{secs:02}")
        } else {
            format!("{secs}s")
        }
    }
}

fn timeline_tick_step(total: f64) -> f64 {
    const STEPS: &[f64] = &[
        0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0,
    ];
    for &step in STEPS {
        if total / step <= 8.0 {
            return step;
        }
    }
    3600.0
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 2 {
        return text.chars().take(max_chars).collect();
    }
    let mut shortened: String = text.chars().take(max_chars - 2).collect();
    shortened.push_str("..");
    shortened
}

struct ButtonPalette {
    idle_fill: Color32,
    idle_stroke: Stroke,
    hover_fill: Color32,
    hover_stroke: Stroke,
    active_fill: Color32,
    active_stroke: Stroke,
}

fn styled_button(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    enabled: bool,
    min_size: Vec2,
    palette: ButtonPalette,
) -> egui::Response {
    ui.scope(|ui| {
        let widgets = &mut ui.style_mut().visuals.widgets;
        widgets.noninteractive.weak_bg_fill = palette.idle_fill;
        widgets.noninteractive.bg_stroke = palette.idle_stroke;
        widgets.inactive.weak_bg_fill = palette.idle_fill;
        widgets.inactive.bg_stroke = palette.idle_stroke;
        widgets.hovered.weak_bg_fill = palette.hover_fill;
        widgets.hovered.bg_stroke = palette.hover_stroke;
        widgets.active.weak_bg_fill = palette.active_fill;
        widgets.active.bg_stroke = palette.active_stroke;
        ui.add_enabled(
            enabled,
            egui::Button::new(text)
                .corner_radius(CornerRadius::ZERO)
                .min_size(min_size),
        )
    })
    .inner
}

fn neutral_button(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    dark: bool,
    enabled: bool,
    min_size: Vec2,
) -> egui::Response {
    styled_button(
        ui,
        text,
        enabled,
        min_size,
        ButtonPalette {
            idle_fill: card_bg(dark),
            idle_stroke: Stroke::new(1.0, border_strong(dark)),
            hover_fill: button_hover_fill(dark),
            hover_stroke: Stroke::new(1.0, accent_border(dark)),
            active_fill: button_active_fill(dark),
            active_stroke: Stroke::new(1.0, accent_fill(dark)),
        },
    )
}

fn toggle_button(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    dark: bool,
    enabled: bool,
    min_size: Vec2,
    selected: bool,
) -> egui::Response {
    if selected {
        styled_button(
            ui,
            text,
            enabled,
            min_size,
            ButtonPalette {
                idle_fill: accent_soft(dark),
                idle_stroke: Stroke::new(1.0, accent_border(dark)),
                hover_fill: button_hover_fill(dark),
                hover_stroke: Stroke::new(1.0, accent_border(dark)),
                active_fill: button_active_fill(dark),
                active_stroke: Stroke::new(1.0, accent_fill(dark)),
            },
        )
    } else {
        neutral_button(ui, text, dark, enabled, min_size)
    }
}

fn primary_button(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    dark: bool,
    enabled: bool,
    min_size: Vec2,
) -> egui::Response {
    styled_button(
        ui,
        text,
        enabled,
        min_size,
        ButtonPalette {
            idle_fill: accent_fill(dark),
            idle_stroke: Stroke::NONE,
            hover_fill: accent_hover_fill(dark),
            hover_stroke: Stroke::NONE,
            active_fill: accent_active_fill(dark),
            active_stroke: Stroke::NONE,
        },
    )
}

fn editor_toolbar_button(ui: &mut egui::Ui, label: &str, dark: bool) -> bool {
    editor_toolbar_button_enabled(ui, label, dark, true).clicked()
}

fn editor_control_button(
    ui: &mut egui::Ui,
    label: &str,
    dark: bool,
    enabled: bool,
) -> egui::Response {
    neutral_button(
        ui,
        RichText::new(label).size(12.0).color(text_primary(dark)),
        dark,
        enabled,
        Vec2::new(28.0, 24.0),
    )
}

fn editor_toolbar_button_enabled(
    ui: &mut egui::Ui,
    label: &str,
    dark: bool,
    enabled: bool,
) -> egui::Response {
    neutral_button(
        ui,
        RichText::new(label).size(11.5).color(text_primary(dark)),
        dark,
        enabled,
        Vec2::new(0.0, 30.0),
    )
}

fn percent_field(ui: &mut egui::Ui, label: &str, value: &mut f32, min: f32, max: f32) -> bool {
    let dark = ui.visuals().dark_mode;
    ui.horizontal(|ui| {
        ui.add_sized(
            [52.0, 18.0],
            egui::Label::new(RichText::new(label).size(11.5).color(muted_text(dark))),
        );
        ui.add(
            egui::DragValue::new(value)
                .speed(0.5)
                .range(min..=max)
                .suffix("%"),
        )
        .changed()
    })
    .inner
}

// ---------------------------------------------------------------------------
// Image page helpers
// ---------------------------------------------------------------------------

const IMAGE_FILTER: &str = "Images (*.png *.jpg *.jpeg *.jpe *.jfif *.webp *.gif *.bmp *.tif *.tiff image/jpeg image/png image/webp image/gif image/bmp image/tiff)";
const ZENITY_IMAGE_FILTER: &str =
    "Images | *.png *.jpg *.jpeg *.jpe *.jfif *.webp *.gif *.bmp *.tif *.tiff";
const VIDEO_FILTER: &str = "Videos (*.mp4 *.m4v *.mov *.mkv *.webm *.avi *.wmv *.flv *.mpg *.mpeg *.mts *.m2ts *.ts *.3gp *.ogv video/mp4 video/x-matroska video/webm video/quicktime video/x-msvideo video/x-ms-wmv video/x-flv video/mpeg video/mp2t video/3gpp video/ogg)";
const ZENITY_VIDEO_FILTER: &str = "Videos | *.mp4 *.m4v *.mov *.mkv *.webm *.avi *.wmv *.flv *.mpg *.mpeg *.mts *.m2ts *.ts *.3gp *.ogv";
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "mts", "m2ts", "ts",
    "3gp", "ogv",
];

fn has_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|extension| VIDEO_EXTENSIONS.contains(&extension.as_str()))
}

fn format_target_value(bytes: u64, unit: SizeUnit) -> String {
    let value = bytes as f64 / unit.multiplier();
    let base = match unit {
        SizeUnit::Kilobytes => 1,
        SizeUnit::Megabytes | SizeUnit::Gigabytes => 2,
    };
    for precision in base..=6 {
        let text = trim_decimal(format!("{value:.precision$}"));
        if bytes == 0 || text != "0" {
            return text;
        }
    }
    trim_decimal(format!("{value:.6}"))
}

fn trim_decimal(text: String) -> String {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

fn parse_target_value(text: &str, unit: SizeUnit) -> Option<u64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_at = trimmed
        .char_indices()
        .find(|(_, c)| c.is_ascii_alphabetic())
        .map(|(index, _)| index);
    let (number_part, suffix) = match split_at {
        Some(index) => (
            trimmed[..index].trim(),
            Some(trimmed[index..].trim().to_ascii_lowercase()),
        ),
        None => (trimmed, None),
    };
    let value: f64 = number_part.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let multiplier = match suffix.as_deref() {
        None => unit.multiplier(),
        Some("b") => 1.0,
        Some("k" | "kb") => 1_000.0,
        Some("kib") => 1024.0,
        Some("m" | "mb") => 1_000_000.0,
        Some("mib") => 1024.0 * 1024.0,
        Some("g" | "gb") => 1_000_000_000.0,
        Some("gib") => 1024.0 * 1024.0 * 1024.0,
        Some(_) => return None,
    };
    let bytes = value * multiplier;
    if !bytes.is_finite() {
        return None;
    }
    if bytes >= u64::MAX as f64 {
        return Some(u64::MAX);
    }
    Some(bytes.round() as u64)
}

fn typed_target(value: u64, max: u64) -> Option<u64> {
    (value > 0).then(|| value.min(max))
}

fn target_slider(ui: &mut egui::Ui, min: u64, max: u64, value: u64, dark: bool) -> Option<u64> {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 28.0),
        Sense::click_and_drag(),
    );
    if min >= max {
        let _ = response.on_hover_cursor(CursorIcon::Default);
        return None;
    }

    let log_min = (min as f64).ln();
    let log_max = (max as f64).ln();
    let span = log_max - log_min;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 3.0, rect.center().y - 2.0),
        egui::pos2(rect.right() - 3.0, rect.center().y + 2.0),
    );

    let mut new_value = value;
    let mut changed = false;
    if response.is_pointer_button_down_on()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let t = f64::from(((pointer.x - track.left()) / track.width()).clamp(0.0, 1.0));
        let candidate = if t <= 0.0 {
            min
        } else if t >= 1.0 {
            max
        } else {
            ((log_min + t * span).exp()).round() as u64
        };
        let candidate = candidate.clamp(min, max);
        if candidate != value {
            new_value = candidate;
            changed = true;
        }
    }

    let t = if new_value <= min {
        0.0
    } else if new_value >= max {
        1.0
    } else {
        ((new_value as f64).ln() - log_min) / span
    };
    let handle_x = track.left() + (t.clamp(0.0, 1.0) as f32) * track.width();
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::ZERO, border_strong(dark));
    painter.rect_filled(
        egui::Rect::from_min_max(track.left_top(), egui::pos2(handle_x, track.bottom())),
        CornerRadius::ZERO,
        accent_fill(dark),
    );
    let handle_active = response.hovered() || response.dragged();
    let handle_width = if handle_active { 6.0 } else { 4.0 };
    painter.rect_filled(
        egui::Rect::from_center_size(
            egui::pos2(handle_x, rect.center().y),
            Vec2::new(handle_width, 20.0),
        ),
        CornerRadius::ZERO,
        if handle_active {
            accent_hover_fill(dark)
        } else {
            accent_fill(dark)
        },
    );

    let cursor = if response.dragged() {
        CursorIcon::Grabbing
    } else {
        CursorIcon::ResizeHorizontal
    };
    let _ = response.on_hover_and_drag_cursor(cursor);
    changed.then_some(new_value)
}

fn target_summary(target: u64, original: u64) -> String {
    let percent_smaller = (1.0 - target as f64 / original as f64) * 100.0;
    if percent_smaller < 0.5 {
        format!("{} (<1% smaller)", image::format_bytes(target))
    } else {
        format!(
            "{} ({percent_smaller:.0}% smaller)",
            image::format_bytes(target)
        )
    }
}

fn target_size_card(
    ui: &mut egui::Ui,
    state: &mut TargetSizeState,
    min: u64,
    max: u64,
    dark: bool,
) {
    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            let before_unit = state.target_unit;
            let mut input_lost_focus = false;
            let mut input_changed = false;
            let mut unit_clicked = false;

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("// target size — adjust slider or type it in")
                        .size(10.5)
                        .color(muted_text(dark)),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let unit_button =
                        egui::Button::new(RichText::new(before_unit.label()).size(11.5))
                            .corner_radius(CornerRadius::ZERO)
                            .min_size(Vec2::new(38.0, 24.0));
                    if ui
                        .add(unit_button)
                        .on_hover_text("Click to change the size unit")
                        .clicked()
                    {
                        unit_clicked = true;
                    }

                    let input = ui.add(
                        egui::TextEdit::singleline(&mut state.target_input)
                            .desired_width(82.0)
                            .font(FontId::monospace(12.5))
                            .align(Align2::RIGHT_CENTER),
                    );
                    input_lost_focus = input.lost_focus();
                    input_changed = input.changed();
                    ui.label(RichText::new("target").size(11.0).color(faint_text(dark)));
                });
            });

            if input_lost_focus {
                let max_text = format_target_value(max, before_unit);
                if state.target_input.trim() == max_text {
                    state.target_bytes = max;
                    state.target_input = max_text;
                    state.target_input_error = false;
                } else {
                    match parse_target_value(&state.target_input, before_unit)
                        .and_then(|value| typed_target(value, max))
                    {
                        Some(value) => {
                            state.target_bytes = value;
                            state.target_input = format_target_value(value, before_unit);
                            state.target_input_error = false;
                        }
                        None => {
                            state.target_input =
                                format_target_value(state.target_bytes, before_unit);
                            state.target_input_error = true;
                        }
                    }
                }
            } else if input_changed
                && let Some(value) = parse_target_value(&state.target_input, before_unit)
                && value > 0
                && value <= max
            {
                state.target_bytes = value;
                state.target_input_error = false;
            }
            if unit_clicked {
                state.target_unit = before_unit.next();
                state.target_input = format_target_value(state.target_bytes, state.target_unit);
                state.target_input_error = false;
            }

            ui.add_space(6.0);
            if let Some(target) = target_slider(ui, min, max, state.target_bytes, dark) {
                state.target_bytes = target;
                state.target_input = format_target_value(target, state.target_unit);
                state.target_input_error = false;
            }

            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("min {}", image::format_bytes(min)))
                        .size(10.5)
                        .color(faint_text(dark)),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("max {} (original)", image::format_bytes(max)))
                            .size(10.5)
                            .color(faint_text(dark)),
                    );
                });
            });
            ui.add_space(2.0);
            if state.target_input_error {
                ui.label(
                    RichText::new("enter a number, for example 1.5")
                        .size(11.0)
                        .color(warn_color(dark)),
                );
            } else if state.target_bytes >= max {
                ui.label(
                    RichText::new("full original size — no compression")
                        .size(11.5)
                        .color(muted_text(dark)),
                );
            } else {
                ui.label(
                    RichText::new(format!(
                        "target: {}",
                        target_summary(state.target_bytes, max)
                    ))
                    .size(11.5)
                    .color(accent_text(dark)),
                );
            }
        });
}

fn pick_image_file(last_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let start = last_dir
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    match Command::new("kdialog")
        .args(["--title", "Import image", "--getopenfilename"])
        .arg(&start)
        .arg(IMAGE_FILTER)
        .output()
    {
        Ok(output) => Ok(parse_dialog_output(&output)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match Command::new("zenity")
                .args(["--file-selection", "--title=Import image"])
                .arg(format!("--filename={}", start.display()))
                .arg(format!("--file-filter={ZENITY_IMAGE_FILTER}"))
                .output()
            {
                Ok(output) => Ok(parse_dialog_output(&output)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err("No file dialog found: install kdialog (KDE) or zenity.".to_owned())
                }
                Err(err) => Err(format!("Could not open a file dialog: {err}")),
            }
        }
        Err(err) => Err(format!("Could not open a file dialog: {err}")),
    }
}

fn pick_save_file(suggested: &Path, format: ImageFormat) -> Result<Option<PathBuf>, String> {
    let kdialog_filter = match format {
        ImageFormat::Jpeg => "JPEG image (*.jpg *.jpeg)",
        ImageFormat::Png => "PNG image (*.png)",
        ImageFormat::WebP => "WebP image (*.webp)",
        ImageFormat::Gif => "GIF image (*.gif)",
        ImageFormat::Bmp => "BMP image (*.bmp)",
        ImageFormat::Tiff => "TIFF image (*.tif *.tiff)",
    };
    match Command::new("kdialog")
        .args(["--title", "Export image", "--getsavefilename"])
        .arg(suggested)
        .arg(kdialog_filter)
        .output()
    {
        Ok(output) => Ok(parse_dialog_output(&output)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let zenity_filter = match format {
                ImageFormat::Jpeg => "JPEG image | *.jpg *.jpeg",
                ImageFormat::Png => "PNG image | *.png",
                ImageFormat::WebP => "WebP image | *.webp",
                ImageFormat::Gif => "GIF image | *.gif",
                ImageFormat::Bmp => "BMP image | *.bmp",
                ImageFormat::Tiff => "TIFF image | *.tif *.tiff",
            };
            match Command::new("zenity")
                .args([
                    "--file-selection",
                    "--save",
                    "--confirm-overwrite",
                    "--title=Export image",
                ])
                .arg(format!("--filename={}", suggested.display()))
                .arg(format!("--file-filter={zenity_filter}"))
                .output()
            {
                Ok(output) => Ok(parse_dialog_output(&output)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err("No file dialog found: install kdialog (KDE) or zenity.".to_owned())
                }
                Err(err) => Err(format!("Could not open a save dialog: {err}")),
            }
        }
        Err(err) => Err(format!("Could not open a save dialog: {err}")),
    }
}

fn pick_video_file(last_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let start = last_dir
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    match Command::new("kdialog")
        .args(["--title", "Import video", "--getopenfilename"])
        .arg(&start)
        .arg(VIDEO_FILTER)
        .output()
    {
        Ok(output) => Ok(parse_dialog_output(&output)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match Command::new("zenity")
                .args(["--file-selection", "--title=Import video"])
                .arg(format!("--filename={}", start.display()))
                .arg(format!("--file-filter={ZENITY_VIDEO_FILTER}"))
                .output()
            {
                Ok(output) => Ok(parse_dialog_output(&output)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err("No file dialog found: install kdialog (KDE) or zenity.".to_owned())
                }
                Err(err) => Err(format!("Could not open a file dialog: {err}")),
            }
        }
        Err(err) => Err(format!("Could not open a file dialog: {err}")),
    }
}

fn parse_dialog_lines(output: &std::process::Output) -> Vec<PathBuf> {
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn pick_video_files(last_dir: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let start = last_dir
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    match Command::new("kdialog")
        .args([
            "--title",
            "Add clips",
            "--multiple",
            "--separate-output",
            "--getopenfilename",
        ])
        .arg(&start)
        .arg(VIDEO_FILTER)
        .output()
    {
        Ok(output) => Ok(parse_dialog_lines(&output)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match Command::new("zenity")
                .args([
                    "--file-selection",
                    "--multiple",
                    "--title=Add clips",
                    "--separator=\n",
                ])
                .arg(format!("--filename={}", start.display()))
                .arg(format!("--file-filter={ZENITY_VIDEO_FILTER}"))
                .output()
            {
                Ok(output) => Ok(parse_dialog_lines(&output)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err("No file dialog found: install kdialog (KDE) or zenity.".to_owned())
                }
                Err(err) => Err(format!("Could not open a file dialog: {err}")),
            }
        }
        Err(err) => Err(format!("Could not open a file dialog: {err}")),
    }
}

fn pick_video_save_file(suggested: &Path, format: VideoFormat) -> Result<Option<PathBuf>, String> {
    let kdialog_filter = match format {
        VideoFormat::Mp4 => "MP4 video (*.mp4)",
        VideoFormat::Mkv => "Matroska video (*.mkv)",
    };
    match Command::new("kdialog")
        .args(["--title", "Export video", "--getsavefilename"])
        .arg(suggested)
        .arg(kdialog_filter)
        .output()
    {
        Ok(output) => Ok(parse_dialog_output(&output)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let zenity_filter = match format {
                VideoFormat::Mp4 => "MP4 video | *.mp4",
                VideoFormat::Mkv => "Matroska video | *.mkv",
            };
            match Command::new("zenity")
                .args([
                    "--file-selection",
                    "--save",
                    "--confirm-overwrite",
                    "--title=Export video",
                ])
                .arg(format!("--filename={}", suggested.display()))
                .arg(format!("--file-filter={zenity_filter}"))
                .output()
            {
                Ok(output) => Ok(parse_dialog_output(&output)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err("No file dialog found: install kdialog (KDE) or zenity.".to_owned())
                }
                Err(err) => Err(format!("Could not open a save dialog: {err}")),
            }
        }
        Err(err) => Err(format!("Could not open a save dialog: {err}")),
    }
}

fn parse_dialog_output(output: &std::process::Output) -> Option<PathBuf> {
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn config_file(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join(tools::APP_ID).join(name))
}

fn last_save_dir_file() -> Option<PathBuf> {
    config_file("last-save-dir")
}

fn load_theme() -> egui::ThemePreference {
    config_file("theme")
        .and_then(|file| load_theme_from(&file))
        .unwrap_or(egui::ThemePreference::System)
}

fn load_theme_from(file: &Path) -> Option<egui::ThemePreference> {
    use egui::ThemePreference::{Dark, Light, System};
    match std::fs::read_to_string(file).ok()?.trim() {
        "system" => Some(System),
        "dark" => Some(Dark),
        "light" => Some(Light),
        _ => None,
    }
}

fn persist_theme(theme: egui::ThemePreference) -> std::io::Result<()> {
    let Some(file) = config_file("theme") else {
        return Ok(());
    };
    persist_theme_to(&file, theme)
}

fn persist_theme_to(file: &Path, theme: egui::ThemePreference) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let value = match theme {
        egui::ThemePreference::System => "system",
        egui::ThemePreference::Dark => "dark",
        egui::ThemePreference::Light => "light",
    };
    std::fs::write(file, value)
}

fn load_last_save_dir() -> Option<PathBuf> {
    load_last_save_dir_from(&last_save_dir_file()?)
}

fn load_last_save_dir_from(file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dir = PathBuf::from(trimmed);
    dir.is_dir().then_some(dir)
}

fn persist_last_save_dir(dir: &Path) -> std::io::Result<()> {
    let Some(file) = last_save_dir_file() else {
        return Ok(());
    };
    persist_last_save_dir_to(&file, dir)
}

fn persist_last_save_dir_to(file: &Path, dir: &Path) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, dir.to_string_lossy().as_bytes())
}

fn warn_banner(ui: &mut egui::Ui, message: &str, dark: bool) {
    Frame::new()
        .fill(warn_soft(dark))
        .stroke(Stroke::new(1.0, warn_border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("[!!]").size(11.0).color(warn_color(dark)));
                ui.label(RichText::new(message).size(12.0).color(text_primary(dark)));
            });
        });
}

fn media_drop_zone(
    ui: &mut egui::Ui,
    dark: bool,
    dragging: bool,
    title: &str,
    formats: &str,
) -> bool {
    let available_height = ui.available_height();
    let top_gap = (available_height - 230.0).max(0.0) * 0.5;
    if top_gap.is_finite() && top_gap > 0.0 {
        ui.add_space(top_gap);
    }
    let size = Vec2::new(ui.available_width(), 230.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let active = dragging || hovered;

    let painter = ui.painter();
    painter.rect_filled(
        rect,
        CornerRadius::ZERO,
        if active {
            hover_bg(dark)
        } else {
            card_bg(dark)
        },
    );
    let border_color = if dragging {
        accent_fill(dark)
    } else if hovered {
        accent_border(dark)
    } else {
        border_strong(dark)
    };
    dotted_rect(painter, rect, border_color);

    let center_x = rect.center().x;
    painter.text(
        egui::pos2(center_x, rect.center().y - 28.0),
        Align2::CENTER_CENTER,
        title,
        FontId::monospace(16.0),
        text_primary(dark),
    );
    painter.text(
        egui::pos2(center_x, rect.center().y + 2.0),
        Align2::CENTER_CENTER,
        "or click to import",
        FontId::monospace(12.5),
        if active {
            accent_text(dark)
        } else {
            muted_text(dark)
        },
    );
    painter.text(
        egui::pos2(center_x, rect.center().y + 32.0),
        Align2::CENTER_CENTER,
        formats,
        FontId::monospace(10.5),
        faint_text(dark),
    );

    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn dotted_rect(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let dot: f32 = 2.0;
    let step: f32 = 8.0;

    let mut x = rect.left();
    while x < rect.right() {
        let width = dot.min(rect.right() - x);
        for y in [rect.top(), rect.bottom() - dot] {
            painter.rect_filled(
                egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(width, dot)),
                CornerRadius::ZERO,
                color,
            );
        }
        x += step;
    }

    let mut y = rect.top();
    while y < rect.bottom() {
        let height = dot.min(rect.bottom() - y);
        for x in [rect.left(), rect.right() - dot] {
            painter.rect_filled(
                egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(dot, height)),
                CornerRadius::ZERO,
                color,
            );
        }
        y += step;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfoCardAction {
    None,
    Change,
    Remove,
}

fn image_info_card(ui: &mut egui::Ui, info: &ImageInfo, dark: bool) -> InfoCardAction {
    let mut action = InfoCardAction::None;
    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("[img]").size(11.0).color(accent_text(dark)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let change = egui::Button::new(RichText::new("change").size(11.0))
                        .corner_radius(CornerRadius::ZERO);
                    if ui
                        .add(change)
                        .on_hover_text("Choose another image")
                        .clicked()
                    {
                        action = InfoCardAction::Change;
                    }
                    let remove = egui::Button::new(
                        RichText::new("remove").size(11.0).color(warn_color(dark)),
                    )
                    .corner_radius(CornerRadius::ZERO);
                    if ui
                        .add(remove)
                        .on_hover_text("Remove this image and go back to import")
                        .clicked()
                    {
                        action = InfoCardAction::Remove;
                    }
                });
            });
            ui.add_space(2.0);
            let name = info.file_name();
            ui.add(
                egui::Label::new(RichText::new(&name).size(14.0).color(text_primary(dark)))
                    .truncate(),
            )
            .on_hover_text(&name);
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{}x{}  ·  {}  ·  {}",
                    info.width,
                    info.height,
                    info.format.label(),
                    image::format_bytes(info.size_bytes)
                ))
                .size(11.5)
                .color(muted_text(dark)),
            );
        });
    action
}

fn video_info_card(ui: &mut egui::Ui, info: &VideoInfo, dark: bool) -> InfoCardAction {
    let mut action = InfoCardAction::None;
    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("[vid]").size(11.0).color(accent_text(dark)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let change = egui::Button::new(RichText::new("change").size(11.0))
                        .corner_radius(CornerRadius::ZERO);
                    if ui
                        .add(change)
                        .on_hover_text("Choose another video")
                        .clicked()
                    {
                        action = InfoCardAction::Change;
                    }
                    let remove = egui::Button::new(
                        RichText::new("remove").size(11.0).color(warn_color(dark)),
                    )
                    .corner_radius(CornerRadius::ZERO);
                    if ui
                        .add(remove)
                        .on_hover_text("Remove this video and go back to import")
                        .clicked()
                    {
                        action = InfoCardAction::Remove;
                    }
                });
            });
            ui.add_space(2.0);
            let name = info.file_name();
            ui.add(
                egui::Label::new(RichText::new(&name).size(14.0).color(text_primary(dark)))
                    .truncate(),
            )
            .on_hover_text(&name);
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{}x{}  ·  {}  ·  {}  ·  {}",
                    info.width,
                    info.height,
                    video::format_duration(info.duration),
                    info.format_label,
                    image::format_bytes(info.size_bytes)
                ))
                .size(11.5)
                .color(muted_text(dark)),
            );
        });
    action
}

fn export_success_card(ui: &mut egui::Ui, outcome: &ExportOutcome, dark: bool) {
    export_result_card(
        ui,
        &outcome.output,
        outcome.size_bytes,
        outcome.format.label(),
        outcome.width,
        outcome.height,
        outcome.note.as_deref(),
        dark,
    );
}

fn video_export_success_card(ui: &mut egui::Ui, outcome: &video::ExportOutcome, dark: bool) {
    export_result_card(
        ui,
        &outcome.output,
        outcome.size_bytes,
        outcome.format.label(),
        outcome.width,
        outcome.height,
        None,
        dark,
    );
}

#[allow(clippy::too_many_arguments)]
fn export_result_card(
    ui: &mut egui::Ui,
    output: &Path,
    size_bytes: u64,
    format_label: &str,
    width: u32,
    height: u32,
    note: Option<&str>,
    dark: bool,
) {
    Frame::new()
        .fill(accent_soft(dark))
        .stroke(Stroke::new(1.0, accent_border(dark)))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("[ok]").size(11.0).color(accent_text(dark)));
                ui.label(
                    RichText::new("exported")
                        .size(12.0)
                        .color(text_primary(dark)),
                );
            });
            ui.add_space(3.0);
            let output_text = output.display().to_string();
            ui.add(
                egui::Label::new(
                    RichText::new(&output_text)
                        .size(11.5)
                        .color(text_primary(dark)),
                )
                .truncate(),
            )
            .on_hover_text(&output_text);
            ui.label(
                RichText::new(format!(
                    "{}  ·  {}  ·  {}x{}",
                    image::format_bytes(size_bytes),
                    format_label,
                    width,
                    height
                ))
                .size(11.0)
                .color(muted_text(dark)),
            );
            if let Some(note) = note {
                ui.add_space(3.0);
                ui.label(RichText::new(note).size(11.5).color(warn_color(dark)));
            }
        });
}

fn format_choices(original: ImageFormat, compressing: bool) -> Vec<(ImageFormat, String)> {
    let mut choices = Vec::new();
    if !compressing || original.has_quality_knob() {
        choices.push((original, format!("Original ({})", original.label())));
    }
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        if format == original || (compressing && !format.has_quality_knob()) {
            continue;
        }
        choices.push((format, format.label().to_owned()));
    }
    choices
}

fn default_export_format(original: ImageFormat, compressing: bool) -> ImageFormat {
    if compressing && !original.has_quality_knob() {
        ImageFormat::Jpeg
    } else {
        original
    }
}

fn video_format_choices(original: Option<VideoFormat>) -> Vec<(VideoFormat, String)> {
    let mut choices = Vec::new();
    if let Some(original) = original {
        choices.push((original, format!("Original ({})", original.label())));
    }
    for format in VideoFormat::ALL {
        if Some(format) == original {
            continue;
        }
        choices.push((format, format.label().to_owned()));
    }
    choices
}

fn default_video_format(original: Option<VideoFormat>) -> VideoFormat {
    original.unwrap_or(VideoFormat::Mp4)
}

fn choice_button(ui: &mut egui::Ui, label: &str, selected: bool, dark: bool) -> bool {
    let text_color = if selected {
        accent_text(dark)
    } else {
        text_primary(dark)
    };
    toggle_button(
        ui,
        RichText::new(label).size(12.0).color(text_color),
        dark,
        true,
        Vec2::new(0.0, 30.0),
        selected,
    )
    .clicked()
}

fn export_dialog_contents(
    ui: &mut egui::Ui,
    dialog: &mut ExportDialogState,
    info: &ImageInfo,
    dark: bool,
) -> DialogAction {
    let mut action = DialogAction::None;
    ui.set_width(460.0);

    ui.label(
        RichText::new("// export")
            .size(10.5)
            .color(accent_text(dark)),
    );
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new(">").size(18.0).color(accent_text(dark)));
        ui.label(
            RichText::new("Export image")
                .size(18.0)
                .color(text_primary(dark)),
        );
    });
    ui.add_space(12.0);

    ui.label(
        RichText::new("// action")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    ui.add_enabled_ui(!dialog.running, |ui| {
        ui.horizontal(|ui| {
            if choice_button(
                ui,
                "Direct export",
                dialog.choice == ExportChoice::Direct,
                dark,
            ) {
                dialog.choice = ExportChoice::Direct;
                dialog.error = None;
                dialog.smallest = None;
            }
            let resize_selected = matches!(dialog.choice, ExportChoice::Resize(_));
            if choice_button(ui, "Resize", resize_selected, dark) && !resize_selected {
                dialog.choice = ExportChoice::Resize(ResizePreset::Shrink50);
                dialog.error = None;
                dialog.smallest = None;
            }
        });
        if let ExportChoice::Resize(current) = dialog.choice {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for preset in ResizePreset::ALL {
                    if choice_button(ui, preset.label(), preset == current, dark) {
                        dialog.choice = ExportChoice::Resize(preset);
                        dialog.error = None;
                        dialog.smallest = None;
                    }
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new("resizes pixels, keeps aspect ratio — no cropping")
                    .size(10.5)
                    .color(faint_text(dark)),
            );
        }
    });
    ui.add_space(12.0);

    ui.label(
        RichText::new("// format")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    ui.add_enabled_ui(!dialog.running, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (format, label) in format_choices(info.format, dialog.target_bytes.is_some()) {
                if choice_button(ui, &label, dialog.format == format, dark) {
                    dialog.format = format;
                    dialog.error = None;
                    dialog.smallest = None;
                }
            }
        });
    });
    ui.add_space(12.0);

    ui.label(
        RichText::new("// summary")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    let target_line = match dialog.target_bytes {
        Some(target) => target_summary(target, info.size_bytes),
        None => "original size — no compression".to_owned(),
    };
    let pixels_line = match dialog.choice {
        ExportChoice::Direct => format!("{}x{} (unchanged)", info.width, info.height),
        ExportChoice::Resize(preset) => {
            let (width, height) = preset.dimensions(info.width, info.height);
            format!(
                "{width}x{height} (from {}x{}, {})",
                info.width,
                info.height,
                preset.label()
            )
        }
    };
    let format_line = if dialog.format == info.format {
        format!("{} (unchanged)", info.format.label())
    } else {
        format!("{} -> {}", info.format.label(), dialog.format.label())
    };
    for (label, value) in [
        ("target", target_line),
        ("pixels", pixels_line),
        ("format", format_line),
    ] {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(format!("{label}:"))
                    .size(11.5)
                    .color(muted_text(dark)),
            );
            ui.label(RichText::new(value).size(11.5).color(text_primary(dark)));
        });
    }

    if let Some(error) = &dialog.error {
        ui.add_space(10.0);
        let banner = if dialog.smallest.is_some() {
            format!("Export failed: {error}")
        } else {
            format!("Export failed: {error} Choose another format or option and try again.")
        };
        warn_banner(ui, &banner, dark);
        if let Some(smallest) = &dialog.smallest {
            ui.add_space(6.0);
            if primary_button(
                ui,
                RichText::new(format!(
                    "save at {} instead",
                    image::format_bytes(smallest.size_bytes)
                ))
                .size(11.5)
                .color(on_accent(dark)),
                dark,
                !dialog.running,
                Vec2::new(0.0, 28.0),
            )
            .clicked()
            {
                action = DialogAction::SaveSmallest;
            }
        }
    }
    if dialog.running {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("exporting...")
                    .size(12.0)
                    .color(accent_text(dark)),
            );
        });
    }

    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if primary_button(
                ui,
                RichText::new("export").size(12.5).color(on_accent(dark)),
                dark,
                !dialog.running,
                Vec2::new(88.0, 32.0),
            )
            .clicked()
            {
                action = DialogAction::Export;
            }
            let cancel_button = egui::Button::new(RichText::new("cancel").size(12.5))
                .corner_radius(CornerRadius::ZERO)
                .min_size(Vec2::new(76.0, 32.0));
            if ui.add_enabled(!dialog.running, cancel_button).clicked() {
                action = DialogAction::Cancel;
            }
        });
    });

    action
}

fn video_export_dialog_contents(
    ui: &mut egui::Ui,
    dialog: &mut VideoExportDialogState,
    info: &VideoInfo,
    dark: bool,
) -> DialogAction {
    let mut action = DialogAction::None;
    ui.set_width(460.0);

    ui.label(
        RichText::new("// export")
            .size(10.5)
            .color(accent_text(dark)),
    );
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new(">").size(18.0).color(accent_text(dark)));
        ui.label(
            RichText::new("Export video")
                .size(18.0)
                .color(text_primary(dark)),
        );
    });
    ui.add_space(12.0);

    let presets = HeightPreset::available(info.height);
    ui.label(
        RichText::new("// action")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    ui.add_enabled_ui(!dialog.running, |ui| {
        ui.horizontal(|ui| {
            if choice_button(
                ui,
                "Direct export",
                dialog.choice == video::ExportChoice::Direct,
                dark,
            ) {
                dialog.choice = video::ExportChoice::Direct;
                dialog.clear_result();
            }
            let resize_selected = matches!(dialog.choice, video::ExportChoice::Resize(_));
            if !presets.is_empty()
                && choice_button(ui, "Resize", resize_selected, dark)
                && !resize_selected
            {
                dialog.choice = video::ExportChoice::Resize(presets[0]);
                dialog.clear_result();
            }
        });
        if let video::ExportChoice::Resize(current) = dialog.choice {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for preset in &presets {
                    if choice_button(ui, preset.label(), *preset == current, dark) {
                        dialog.choice = video::ExportChoice::Resize(*preset);
                        dialog.clear_result();
                    }
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new("scales height, keeps aspect ratio — no cropping")
                    .size(10.5)
                    .color(faint_text(dark)),
            );
        }
    });
    ui.add_space(12.0);

    ui.label(
        RichText::new("// format")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    ui.add_enabled_ui(!dialog.running, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (format, label) in video_format_choices(info.original_format) {
                if choice_button(ui, &label, dialog.format == format, dark) {
                    dialog.format = format;
                    dialog.clear_result();
                }
            }
        });
    });
    ui.add_space(12.0);

    ui.label(
        RichText::new("// summary")
            .size(10.5)
            .color(muted_text(dark)),
    );
    ui.add_space(4.0);
    let target_line = match dialog.target_bytes {
        Some(target) => target_summary(target, info.size_bytes),
        None => "original size — no compression".to_owned(),
    };
    let resolution_line = match dialog.choice {
        video::ExportChoice::Direct => format!("{}x{} (unchanged)", info.width, info.height),
        video::ExportChoice::Resize(preset) => {
            let (width, height) = preset.dimensions(info.width, info.height);
            format!(
                "{width}x{height} (from {}x{}, {})",
                info.width,
                info.height,
                preset.label()
            )
        }
    };
    let format_line = if Some(dialog.format) == info.original_format {
        format!("{} (unchanged)", info.format_label)
    } else {
        format!("{} -> {}", info.format_label, dialog.format.label())
    };
    for (label, value) in [
        ("target", target_line),
        ("resolution", resolution_line),
        ("format", format_line),
    ] {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(format!("{label}:"))
                    .size(11.5)
                    .color(muted_text(dark)),
            );
            ui.label(RichText::new(value).size(11.5).color(text_primary(dark)));
        });
    }

    if let Some(error) = &dialog.error {
        ui.add_space(10.0);
        let banner = if dialog.overshoot.is_some() {
            error.clone()
        } else {
            format!("Export failed: {error} Choose another option and try again.")
        };
        warn_banner(ui, &banner, dark);
        if let Some(overshoot) = &dialog.overshoot {
            ui.add_space(6.0);
            let save_label = format!(
                "save at {} instead",
                image::format_bytes(overshoot.size_bytes)
            );
            ui.horizontal(|ui| {
                if overshoot.can_retry
                    && primary_button(
                        ui,
                        RichText::new("try again").size(11.5).color(on_accent(dark)),
                        dark,
                        !dialog.running,
                        Vec2::new(0.0, 28.0),
                    )
                    .clicked()
                {
                    action = DialogAction::TryAgain;
                }
                if neutral_button(
                    ui,
                    RichText::new(save_label)
                        .size(11.5)
                        .color(text_primary(dark)),
                    dark,
                    !dialog.running,
                    Vec2::new(0.0, 28.0),
                )
                .clicked()
                {
                    action = DialogAction::AcceptOvershoot;
                }
            });
        }
    }
    if dialog.running {
        ui.add_space(12.0);
        let (status, fraction) = if dialog.cancelling {
            ("cancelling...".to_owned(), None)
        } else if let Some(progress) = &dialog.progress {
            (
                format!(
                    "exporting... {} — {:.0}%",
                    progress.label,
                    progress.fraction * 100.0
                ),
                Some(progress.fraction),
            )
        } else {
            ("exporting...".to_owned(), None)
        };
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new(status).size(12.0).color(accent_text(dark)));
        });
        if let Some(fraction) = fraction {
            ui.add_space(8.0);
            progress_bar(ui, fraction, dark);
        }
    }

    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if primary_button(
                ui,
                RichText::new("export").size(12.5).color(on_accent(dark)),
                dark,
                !dialog.running,
                Vec2::new(88.0, 32.0),
            )
            .clicked()
            {
                action = DialogAction::Export;
            }
            let cancel_button = egui::Button::new(RichText::new("cancel").size(12.5))
                .corner_radius(CornerRadius::ZERO)
                .min_size(Vec2::new(76.0, 32.0));
            if ui.add_enabled(!dialog.cancelling, cancel_button).clicked() {
                action = DialogAction::Cancel;
            }
        });
    });

    action
}

fn progress_bar(ui: &mut egui::Ui, fraction: f32, dark: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 12.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, card_bg(dark));
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, border(dark)),
        StrokeKind::Inside,
    );
    let fraction = fraction.clamp(0.0, 1.0);
    if fraction > 0.0 {
        let inner =
            egui::Rect::from_min_max(rect.min + Vec2::splat(2.0), rect.max - Vec2::splat(2.0));
        let fill = egui::Rect::from_min_size(
            inner.min,
            Vec2::new(inner.width() * fraction, inner.height()),
        );
        painter.rect_filled(fill, CornerRadius::ZERO, accent_fill(dark));
    }
}

// ---------------------------------------------------------------------------
// Theme helpers
// ---------------------------------------------------------------------------

fn next_theme(theme: egui::ThemePreference) -> egui::ThemePreference {
    use egui::ThemePreference::{Dark, Light, System};
    match theme {
        System => Dark,
        Dark => Light,
        Light => System,
    }
}

fn theme_name(theme: egui::ThemePreference) -> &'static str {
    use egui::ThemePreference::{Dark, Light, System};
    match theme {
        System => "System",
        Dark => "Dark",
        Light => "Light",
    }
}

fn page_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(10, 10, 10)
    } else {
        Color32::from_rgb(250, 250, 248)
    }
}

fn sidebar_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(7, 7, 7)
    } else {
        Color32::from_rgb(240, 240, 236)
    }
}

fn card_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(17, 17, 17)
    } else {
        Color32::from_rgb(255, 255, 255)
    }
}

fn border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(38, 38, 38)
    } else {
        Color32::from_rgb(214, 214, 208)
    }
}

fn border_strong(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(64, 64, 64)
    } else {
        Color32::from_rgb(168, 168, 160)
    }
}

fn hover_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(24, 24, 24)
    } else {
        Color32::from_rgb(232, 232, 227)
    }
}

fn text_primary(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(238, 238, 238)
    } else {
        Color32::from_rgb(17, 17, 17)
    }
}

fn muted_text(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(150, 150, 150)
    } else {
        Color32::from_rgb(92, 92, 88)
    }
}

fn faint_text(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(100, 100, 100)
    } else {
        Color32::from_rgb(130, 130, 125)
    }
}

fn accent_text(dark: bool) -> Color32 {
    if dark { ACCENT_DARK } else { ACCENT_LIGHT }
}

fn accent_fill(dark: bool) -> Color32 {
    if dark { ACCENT_DARK } else { ACCENT_LIGHT }
}

fn on_accent(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(7, 7, 7)
    } else {
        Color32::WHITE
    }
}

fn accent_soft(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(61, 220, 132, 18)
    } else {
        Color32::from_rgb(226, 245, 234)
    }
}

fn accent_border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(61, 220, 132, 110)
    } else {
        Color32::from_rgb(120, 190, 150)
    }
}

fn button_hover_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(24, 48, 35)
    } else {
        Color32::from_rgb(230, 246, 237)
    }
}

fn button_active_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(38, 78, 56)
    } else {
        Color32::from_rgb(214, 240, 226)
    }
}

fn accent_hover_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(102, 235, 160)
    } else {
        Color32::from_rgb(18, 112, 54)
    }
}

fn accent_active_fill(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(48, 195, 116)
    } else {
        Color32::from_rgb(16, 100, 48)
    }
}

fn ok_color(dark: bool) -> Color32 {
    if dark { ACCENT_DARK } else { ACCENT_LIGHT }
}

fn offline_text(dark: bool) -> Color32 {
    if dark { OFFLINE_DARK } else { OFFLINE_LIGHT }
}

fn offline_soft(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(58, 22, 22)
    } else {
        Color32::from_rgb(254, 226, 226)
    }
}

fn offline_border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(127, 29, 29)
    } else {
        Color32::from_rgb(220, 38, 38)
    }
}

fn warn_color(dark: bool) -> Color32 {
    if dark { WARN_AMBER } else { WARN_LIGHT }
}

fn warn_soft(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(245, 165, 36, 18)
    } else {
        Color32::from_rgb(254, 243, 219)
    }
}

fn warn_border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(245, 165, 36, 90)
    } else {
        Color32::from_rgb(232, 190, 120)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_cycle_visits_every_mode() {
        use egui::ThemePreference::{Dark, Light, System};
        assert_eq!(next_theme(System), Dark);
        assert_eq!(next_theme(Dark), Light);
        assert_eq!(next_theme(Light), System);
    }

    #[test]
    fn remembers_theme_preference() {
        use egui::ThemePreference::{Dark, Light, System};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("lmt-theme-{}-{stamp}", std::process::id()));
        let file = root.join("config").join("theme");

        assert_eq!(load_theme_from(&file), None);
        for theme in [Dark, Light, System] {
            persist_theme_to(&file, theme).expect("theme can be written");
            assert_eq!(load_theme_from(&file), Some(theme));
        }
        std::fs::write(&file, "neon").expect("theme can be overwritten");
        assert_eq!(load_theme_from(&file), None);

        std::fs::remove_dir_all(&root).expect("temp root can be removed");
    }

    #[test]
    fn parses_portal_color_scheme_replies() {
        assert_eq!(
            parse_color_scheme("(<<uint32 1>>,)"),
            Some(egui::Theme::Dark)
        );
        assert_eq!(
            parse_color_scheme("(<<uint32 2>>,)"),
            Some(egui::Theme::Light)
        );
        assert_eq!(parse_color_scheme("(<<uint32 0>>,)"), None);
        assert_eq!(parse_color_scheme("no value here"), None);
    }

    #[test]
    fn target_text_round_trips_through_units() {
        let bytes = 5_000_000;
        let text = format_target_value(bytes, SizeUnit::Megabytes);
        assert_eq!(text, "5");
        assert_eq!(parse_target_value(&text, SizeUnit::Megabytes), Some(bytes));
        assert_eq!(format_target_value(1500, SizeUnit::Kilobytes), "1.5");
        assert_eq!(format_target_value(2000, SizeUnit::Megabytes), "0.002");
        assert_eq!(parse_target_value("1.5", SizeUnit::Kilobytes), Some(1500));
        assert_eq!(parse_target_value("", SizeUnit::Kilobytes), None);
        assert_eq!(parse_target_value("abc", SizeUnit::Kilobytes), None);
        assert_eq!(parse_target_value("-2", SizeUnit::Kilobytes), None);
        assert_eq!(
            parse_target_value("50 kb", SizeUnit::Megabytes),
            Some(50_000)
        );
        assert_eq!(
            parse_target_value("1.5mb", SizeUnit::Kilobytes),
            Some(1_500_000)
        );
    }

    #[test]
    fn typed_targets_below_the_slider_minimum_are_honored() {
        assert_eq!(typed_target(2_048, 10_000_000), Some(2_048));
        assert_eq!(typed_target(0, 10_000_000), None);
        assert_eq!(typed_target(20_000_000, 10_000_000), Some(10_000_000));
    }

    #[test]
    fn units_cycle_and_auto_pick_a_sensible_scale() {
        assert_eq!(SizeUnit::auto(500_000), SizeUnit::Kilobytes);
        assert_eq!(SizeUnit::auto(5_000_000), SizeUnit::Megabytes);
        assert_eq!(SizeUnit::auto(2_000_000_000), SizeUnit::Gigabytes);
        assert_eq!(SizeUnit::Kilobytes.next(), SizeUnit::Megabytes);
        assert_eq!(SizeUnit::Megabytes.next(), SizeUnit::Gigabytes);
        assert_eq!(SizeUnit::Gigabytes.next(), SizeUnit::Kilobytes);
    }

    #[test]
    fn remembers_last_save_directory() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("lmt-state-{}-{stamp}", std::process::id()));
        let saved = root.join("saved");
        std::fs::create_dir_all(&saved).expect("temp dir can be created");
        let file = root.join("config").join("last-save-dir");

        persist_last_save_dir_to(&file, &saved).expect("state can be written");
        assert_eq!(load_last_save_dir_from(&file), Some(saved.clone()));

        std::fs::remove_dir_all(&saved).expect("saved dir can be removed");
        assert_eq!(load_last_save_dir_from(&file), None);

        std::fs::remove_dir_all(&root).expect("temp root can be removed");
    }

    #[test]
    fn format_choices_keep_original_and_offer_alternatives() {
        let choices = format_choices(ImageFormat::Jpeg, false);
        let labels: Vec<&str> = choices.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, ["Original (JPEG)", "PNG", "WebP"]);
        let choices = format_choices(ImageFormat::Gif, false);
        let labels: Vec<&str> = choices.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, ["Original (GIF)", "JPEG", "PNG", "WebP"]);
    }

    #[test]
    fn compressing_hides_lossless_formats_and_defaults_to_jpeg() {
        let labels = |original| -> Vec<String> {
            format_choices(original, true)
                .into_iter()
                .map(|(_, label)| label)
                .collect()
        };
        assert_eq!(labels(ImageFormat::Png), ["JPEG", "WebP"]);
        assert_eq!(labels(ImageFormat::Gif), ["JPEG", "WebP"]);
        assert_eq!(labels(ImageFormat::Jpeg), ["Original (JPEG)", "WebP"]);
        assert_eq!(labels(ImageFormat::WebP), ["Original (WebP)", "JPEG"]);
        assert_eq!(
            default_export_format(ImageFormat::Png, true),
            ImageFormat::Jpeg
        );
        assert_eq!(
            default_export_format(ImageFormat::Png, false),
            ImageFormat::Png
        );
    }

    #[test]
    fn import_filter_covers_jpeg_extensions_and_mime_types() {
        for needle in ["*.jpg", "*.jpeg", "*.jpe", "*.jfif", "image/jpeg"] {
            assert!(IMAGE_FILTER.contains(needle), "missing {needle}");
            if needle != "image/jpeg" {
                assert!(ZENITY_IMAGE_FILTER.contains(needle), "missing {needle}");
            }
        }
    }

    #[test]
    fn video_format_choices_keep_original_when_supported() {
        let labels = |original| -> Vec<String> {
            video_format_choices(original)
                .into_iter()
                .map(|(_, label)| label)
                .collect()
        };
        assert_eq!(labels(Some(VideoFormat::Mp4)), ["Original (MP4)", "MKV"]);
        assert_eq!(labels(Some(VideoFormat::Mkv)), ["Original (MKV)", "MP4"]);
        assert_eq!(labels(None), ["MP4", "MKV"]);
        assert_eq!(
            default_video_format(Some(VideoFormat::Mp4)),
            VideoFormat::Mp4
        );
        assert_eq!(
            default_video_format(Some(VideoFormat::Mkv)),
            VideoFormat::Mkv
        );
        assert_eq!(default_video_format(None), VideoFormat::Mp4);
    }

    #[test]
    fn video_import_filter_covers_video_extensions_and_drop_routing() {
        for needle in [
            "*.mp4",
            "*.mkv",
            "*.webm",
            "*.mov",
            "video/mp4",
            "video/webm",
            "video/x-matroska",
        ] {
            assert!(VIDEO_FILTER.contains(needle), "missing {needle}");
            if !needle.starts_with("video/") {
                assert!(ZENITY_VIDEO_FILTER.contains(needle), "missing {needle}");
            }
        }
        assert!(has_video_extension(Path::new("/tmp/clip.MKV")));
        assert!(has_video_extension(Path::new("/tmp/clip.webm")));
        assert!(!has_video_extension(Path::new("/tmp/photo.png")));
    }

    fn fake_editor_clip(name: &str, duration: f64) -> editor::Clip {
        editor::Clip::new(VideoInfo {
            path: PathBuf::from(name),
            width: 640,
            height: 360,
            duration,
            format_label: "MP4".to_owned(),
            original_format: Some(VideoFormat::Mp4),
            has_audio: true,
            fps: 30.0,
            size_bytes: 1_000,
        })
    }

    #[test]
    fn editor_helpers_map_time_and_reorder_clips() {
        let clips = vec![
            fake_editor_clip("a.mp4", 2.0),
            fake_editor_clip("b.mp4", 2.0),
            fake_editor_clip("c.mp4", 2.0),
        ];
        assert_eq!(active_clip_at(&clips, 0.0), Some((0, 0.0)));
        assert_eq!(active_clip_at(&clips, 1.5), Some((0, 1.5)));
        assert_eq!(active_clip_at(&clips, 2.0), Some((1, 0.0)));
        assert_eq!(active_clip_at(&clips, 6.0), Some((2, 2.0)));
        assert_eq!(clip_drop_index(&clips, 0, 3.2), 1);
        assert_eq!(clip_drop_index(&clips, 0, 5.5), 2);
        assert_eq!(clip_drop_index(&clips, 2, 0.5), 0);

        let mut overlays = vec![
            editor::Overlay::new_box(0.0, 2.0),
            editor::Overlay::new_text(1.0, 2.0),
            editor::Overlay::new_box(2.0, 1.0),
        ];
        assert_eq!(overlay_rows(&overlays), vec![2, 1, 0]);
        overlays.remove(1);
        assert_eq!(overlay_rows(&overlays), vec![0, 0]);

        let mut fast = fake_editor_clip("fast.mp4", 4.0);
        fast.set_speed(2.0);
        fast.set_in_point(1.0);
        fast.set_out_point(3.0);
        let fast_clips = vec![fast];
        assert!((editor::project_duration(&fast_clips) - 1.0).abs() < 1e-9);
        assert_eq!(active_clip_at(&fast_clips, 0.75), Some((0, 0.75)));
        let preview = preview_request(&fast_clips, 0.75).expect("preview request");
        assert_eq!(preview.key.seek_ms, 2_500);

        assert_eq!(format_editor_time(0.0), "0:00.0");
        assert_eq!(format_editor_time(65.5), "1:05.5");
        assert_eq!(format_speed_label(1.0), "1x");
        assert_eq!(format_speed_label(0.5), "0.5x");
        assert_eq!(format_speed_label(1.25), "1.25x");
        assert_eq!(format_source_fps(30.0), "30");
        assert_eq!(format_source_fps(29.970_03), "29.97");
        let mut smooth = fake_editor_clip("smooth.mp4", 2.0);
        assert_eq!(smooth.target_fps(), 30);
        smooth.smooth_motion = true;
        smooth.set_speed(0.5);
        assert_eq!(smooth.target_fps(), 60);
        smooth.frame_multiplier = 2;
        assert_eq!(smooth.target_fps(), 120);
        assert_eq!(
            editor::project_fps(&[fake_editor_clip("plain.mp4", 2.0), smooth]),
            120
        );
        assert_eq!(truncate_label("abcdef", 4), "ab..");
        assert_eq!(truncate_label("abc", 4), "abc");
    }

    #[test]
    fn editor_undo_restores_snapshots_and_coalesces_gestures() {
        let mut state = EditorState::new();
        state.clips = vec![
            fake_editor_clip("a.mp4", 5.0),
            fake_editor_clip("b.mp4", 5.0),
        ];
        state.selected_clip = Some(1);
        state.playhead = 3.0;

        state.record_undo_before_change();
        state.clips.remove(1);
        state.selected_clip = Some(0);
        state.playhead = 1.0;
        assert!(state.undo());
        assert_eq!(state.clips.len(), 2);
        assert_eq!(state.selected_clip, Some(1));
        assert_eq!(state.playhead, 3.0);
        assert!(!state.undo());

        state.begin_undo_gesture();
        state.clips[0].set_out_point(4.0);
        state.mark_pending_undo_dirty();
        state.clips[0].set_out_point(2.5);
        state.mark_pending_undo_dirty();
        state.finish_undo_gesture();
        assert_eq!(state.clips[0].out_point, 2.5);
        assert!(state.undo());
        assert_eq!(state.clips[0].out_point, 5.0);
        assert!(!state.undo());

        state.begin_undo_gesture();
        state.finish_undo_gesture();
        assert!(!state.undo());
    }

    #[test]
    fn editor_redo_replays_undone_changes_until_a_new_edit() {
        let mut state = EditorState::new();
        state.clips = vec![fake_editor_clip("a.mp4", 5.0)];
        state.playhead = 1.0;

        state.begin_undo_gesture();
        state.clips[0].set_out_point(3.0);
        state.mark_pending_undo_dirty();
        state.finish_undo_gesture();
        assert!(state.can_undo());
        assert!(!state.can_redo());

        state.record_undo_before_change();
        state.clips[0].set_out_point(2.0);
        assert!(state.undo());
        assert_eq!(state.clips[0].out_point, 3.0);
        assert!(state.can_redo());
        assert!(state.undo());
        assert_eq!(state.clips[0].out_point, 5.0);
        assert!(state.redo());
        assert_eq!(state.clips[0].out_point, 3.0);
        assert!(state.redo());
        assert_eq!(state.clips[0].out_point, 2.0);
        assert!(!state.redo());

        assert!(state.undo());
        assert!(state.can_redo());
        state.record_undo_before_change();
        state.clips[0].set_out_point(4.0);
        assert!(!state.can_redo());
        assert!(!state.redo());
    }

    #[test]
    fn timeline_geometry_tracks_scroll_offset() {
        let clips = vec![fake_editor_clip("long.mp4", 60.0)];
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1000.0, 150.0));
        let at_start = TimelineGeometry::new(rect, 100.0, 800.0, 60.0, 30.0, 0.0, &clips, &[], &[]);
        assert_eq!(at_start.max_scroll, 1200.0);
        assert!((at_start.clip_rects[0].left() - 100.0).abs() < 1e-3);
        assert!((at_start.time_for(500.0) - (400.0 / 30.0)).abs() < 1e-3);
        assert!((at_start.scrollbar_thumb().left() - 100.0).abs() < 1e-3);

        let scrolled =
            TimelineGeometry::new(rect, 100.0, 800.0, 60.0, 30.0, 600.0, &clips, &[], &[]);
        assert!((scrolled.clip_rects[0].left() + 500.0).abs() < 1e-3);
        assert!((scrolled.clip_rects[0].right() - 1300.0).abs() < 1e-3);
        assert!((scrolled.time_for(100.0) - 20.0).abs() < 1e-3);
        assert!((scrolled.time_for(500.0) - 1000.0 / 30.0).abs() < 1e-3);
        let thumb = scrolled.scrollbar_thumb();
        assert!(thumb.left() > at_start.scrollbar_thumb().left());
        assert!(thumb.right() <= scrolled.scrollbar.right() + 1e-3);

        let at_end = TimelineGeometry::new(
            rect,
            100.0,
            800.0,
            60.0,
            30.0,
            at_start.max_scroll,
            &clips,
            &[],
            &[],
        );
        assert!((at_end.clip_rects[0].right() - (900.0 - 200.0)).abs() < 1e-3);
    }

    #[test]
    fn timeline_trim_out_auto_scroll_keeps_extending_past_the_scroll_end() {
        let view = 1000.0_f32;
        let track_left = 100.0_f32;
        let origin = 10.0_f64;
        let source = 30.0_f64;
        let press_pps = timeline_effective_pps(30.0, origin, view, None);
        assert!((press_pps - 100.0).abs() < 1e-3);

        let locked = Some(press_pps);
        assert!((timeline_effective_pps(30.0, 20.0, view, locked) - press_pps).abs() < 1e-3);
        assert!(timeline_effective_pps(30.0, 20.0, view, None) < press_pps);

        let start_x = track_left + origin as f32 * press_pps;
        let mut out = origin;
        let mut scroll = 0.0_f32;
        for _ in 0..120 {
            let pps = timeline_effective_pps(30.0, out, view, locked);
            // Mirror the drag frame order: auto-scroll first (unclamped at the old
            // end), extend from the combined delta, then clamp to the new content.
            let next_scroll = (scroll + TIMELINE_AUTO_SCROLL_SPEED / 60.0).max(0.0);
            let delta = timeline_drag_delta(start_x, start_x, 0.0, next_scroll, pps);
            out = (origin + delta).clamp(0.0, source);
            let (_, max_scroll) = timeline_scroll_limits(out, pps, view);
            scroll = next_scroll.clamp(0.0, max_scroll);
        }
        assert!(out > 29.0, "clip out point stalled at {out}");

        let release_pps = timeline_effective_pps(30.0, out, view, None);
        let scroll = timeline_scroll_preserving_time(out, start_x, track_left, release_pps);
        assert!(
            scroll < 0.01,
            "release should snap back to the start of the fitted view"
        );
    }

    #[test]
    fn timeline_auto_scroll_and_drag_time_follow_edges() {
        let left = 100.0_f32;
        let width = 800.0_f32;
        assert_eq!(timeline_auto_scroll_speed(500.0, left, width), 0.0);
        assert!(timeline_auto_scroll_speed(left + 1.0, left, width) < 0.0);
        assert!(timeline_auto_scroll_speed(left + width - 1.0, left, width) > 0.0);
        assert_eq!(
            timeline_auto_scroll_speed(left - 50.0, left, width),
            -TIMELINE_AUTO_SCROLL_SPEED
        );
        assert_eq!(
            timeline_auto_scroll_speed(left + width + 50.0, left, width),
            TIMELINE_AUTO_SCROLL_SPEED
        );

        let delta = timeline_drag_delta(500.0, 400.0, 100.0, 160.0, 30.0);
        assert!((delta - 160.0 / 30.0).abs() < 1e-4);
        assert!((timeline_time_at(500.0, 100.0, 30.0, 60.0, 60.0) - 46.0 / 3.0).abs() < 1e-4);
        assert_eq!(timeline_time_at(500.0, 100.0, 30.0, 2000.0, 60.0), 60.0);
    }

    #[test]
    fn runtime_recheck_feedback_reports_the_result() {
        let tool = |name: &str| ToolInfo {
            path: PathBuf::from(format!("/usr/bin/{name}")),
            version: format!("{name} version 8.0"),
        };
        let ready = FfmpegStatus {
            ffmpeg: Some(tool("ffmpeg")),
            ffprobe: Some(tool("ffprobe")),
        };
        let missing_probe = FfmpegStatus {
            ffmpeg: Some(tool("ffmpeg")),
            ffprobe: None,
        };
        let missing_both = FfmpegStatus {
            ffmpeg: None,
            ffprobe: None,
        };
        assert_eq!(
            runtime_recheck_message(&ready),
            "re-checked: ffmpeg and ffprobe ready"
        );
        assert_eq!(
            runtime_recheck_message(&missing_probe),
            "re-checked: ffprobe missing"
        );
        assert_eq!(
            runtime_recheck_message(&missing_both),
            "re-checked: ffmpeg and ffprobe missing"
        );
    }

    #[test]
    fn ui_symbols_are_covered_by_the_default_fonts() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let nav_glyphs: String = Section::ALL.iter().map(|section| section.glyph()).collect();
            let text_glyphs =
                "v1.0.2 · — $ >_ // [ok] [ok] [--] [!!] -> [ ] 0123456789.%,:+-()x✂⎘🗑";

            ui.ctx().fonts_mut(|fonts| {
                let font = FontId::proportional(14.0);
                for c in nav_glyphs.chars().chain(text_glyphs.chars()) {
                    assert!(
                        fonts.has_glyph(&font, c),
                        "default egui fonts are missing glyph {c:?} (U+{:04X})",
                        c as u32
                    );
                }
            });
        });
        output.textures_delta.clear();
    }
}
