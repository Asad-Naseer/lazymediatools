//! Timeline editing model plus ffmpeg-backed preview frames and single-pass
//! timeline export (trim, reorder, audio levels, black boxes and text).

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::video::{VideoFormat, VideoInfo};

/// Clips cannot be trimmed shorter than this (seconds on the timeline).
pub const MIN_CLIP_DURATION: f64 = 0.1;
/// Slowest playback speed for a clip.
pub const MIN_CLIP_SPEED: f64 = 0.25;
/// Fastest playback speed for a clip.
pub const MAX_CLIP_SPEED: f64 = 4.0;
/// Overlays cannot be shorter than this (seconds).
pub const MIN_OVERLAY_DURATION: f64 = 0.1;
/// Default duration for a newly added overlay (seconds).
pub const DEFAULT_OVERLAY_DURATION: f64 = 3.0;

/// Base timeline/export frame rate used when no clip asks for more frames.
pub const OUTPUT_FPS: u32 = 30;
/// Highest frame multiplier offered for minterpolate frame generation.
pub const MAX_FRAME_MULTIPLIER: u8 = 3;
/// Minterpolate settings for smooth, motion-compensated frame generation.
const MINTERPOLATE_OPTIONS: &str = "mi_mode=mci:mc_mode=aobmc:me_mode=bilat:vsbmc=0";
const PREVIEW_MAX_WIDTH: u32 = 640;
const PREVIEW_MAX_HEIGHT: u32 = 360;
/// Bump when cached preview rendering settings or filters change.
const RENDER_CACHE_VERSION: u32 = 1;
/// Approximate Advance width of Hack glyphs as a fraction of font size.
pub const TEXT_CHAR_WIDTH_RATIO: f32 = 0.602;
/// Line box height as a fraction of font size.
pub const TEXT_LINE_HEIGHT_RATIO: f32 = 1.25;

/// One clip on the editor timeline.
#[derive(Debug, Clone)]
pub struct Clip {
    pub info: VideoInfo,
    /// Absolute source in-point, in seconds.
    pub in_point: f64,
    /// Absolute source out-point, in seconds.
    pub out_point: f64,
    /// Linear gain, `1.0` is unchanged.
    pub volume: f64,
    pub muted: bool,
    pub fade_in: f64,
    pub fade_out: f64,
    /// Speed multiplier: below `1.0` slows down, above `1.0` speeds up.
    pub speed: f64,
    /// Keep audio pitch unchanged when the speed differs from `1.0`.
    pub keep_pitch: bool,
    /// Generate in-between frames with ffmpeg minterpolate.
    pub smooth_motion: bool,
    /// Frame multiplier for minterpolate (`1` = speed-compensated source fps,
    /// `2` = double, `3` = triple).
    pub frame_multiplier: u8,
}

impl Clip {
    pub fn new(info: VideoInfo) -> Self {
        let duration = info.duration.max(MIN_CLIP_DURATION);
        Self {
            info,
            in_point: 0.0,
            out_point: duration,
            volume: 1.0,
            muted: false,
            fade_in: 0.0,
            fade_out: 0.0,
            speed: 1.0,
            keep_pitch: true,
            smooth_motion: false,
            frame_multiplier: 1,
        }
    }

    pub fn speed_factor(&self) -> f64 {
        if self.speed.is_finite() {
            self.speed.clamp(MIN_CLIP_SPEED, MAX_CLIP_SPEED)
        } else {
            1.0
        }
    }

    pub fn set_speed(&mut self, value: f64) {
        self.speed = if value.is_finite() {
            value.clamp(MIN_CLIP_SPEED, MAX_CLIP_SPEED)
        } else {
            1.0
        };
    }

    /// Source footage consumed by this clip before speed is applied.
    pub fn source_duration(&self) -> f64 {
        (self.out_point - self.in_point).max(0.0)
    }

    /// Timeline duration after applying speed.
    pub fn duration(&self) -> f64 {
        self.source_duration() / self.speed_factor()
    }

    pub fn frame_multiplier_factor(&self) -> u32 {
        u32::from(self.frame_multiplier.clamp(1, MAX_FRAME_MULTIPLIER))
    }

    /// Target frame rate for this clip. Smooth clips ask for
    /// `source_fps * frame_multiplier / speed`; unsmoothed clips keep the base rate.
    pub fn target_fps(&self) -> u32 {
        if !self.smooth_motion {
            return OUTPUT_FPS;
        }
        let source_fps = if self.info.fps.is_finite() && self.info.fps > 0.0 {
            self.info.fps
        } else {
            f64::from(OUTPUT_FPS)
        };
        let target = source_fps * f64::from(self.frame_multiplier_factor()) / self.speed_factor();
        if !target.is_finite() {
            return OUTPUT_FPS;
        }
        (target.round() as u32).max(OUTPUT_FPS)
    }

    /// Source span that keeps the clip at least `MIN_CLIP_DURATION` on the timeline.
    pub fn min_source_span(&self) -> f64 {
        (MIN_CLIP_DURATION * self.speed_factor()).min(self.info.duration)
    }

    pub fn effective_volume(&self) -> f64 {
        if self.muted { 0.0 } else { self.volume }
    }

    pub fn set_in_point(&mut self, value: f64) {
        let min_span = self.min_source_span();
        self.in_point = value.clamp(0.0, (self.out_point - min_span).max(0.0));
    }

    pub fn set_out_point(&mut self, value: f64) {
        let min_span = self.min_source_span();
        self.out_point = value.clamp(
            (self.in_point + min_span).min(self.info.duration),
            self.info.duration,
        );
    }
}

/// A timed overlay drawn over the composited timeline.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayKind {
    /// Normalized (0..1) rectangle in project frame coordinates.
    Box {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    /// Normalized top-left position; `size` is a fraction of frame height and
    /// `width` is the normalized wrap-box width.
    Text {
        text: String,
        x: f32,
        y: f32,
        size: f32,
        width: f32,
        wrap: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Overlay {
    pub kind: OverlayKind,
    /// Timeline start, in seconds.
    pub start: f64,
    /// Timeline duration, in seconds.
    pub duration: f64,
}

impl Overlay {
    pub fn new_box(start: f64, duration: f64) -> Self {
        Self {
            kind: OverlayKind::Box {
                x: 0.28,
                y: 0.28,
                width: 0.44,
                height: 0.44,
            },
            start,
            duration,
        }
    }

    pub fn new_text(start: f64, duration: f64) -> Self {
        Self {
            kind: OverlayKind::Text {
                text: "Your text".to_owned(),
                x: 0.14,
                y: 0.12,
                size: 0.09,
                width: 0.4,
                wrap: true,
            },
            start,
            duration,
        }
    }

    pub fn end(&self) -> f64 {
        self.start + self.duration
    }

    pub fn active_at(&self, seconds: f64) -> bool {
        seconds >= self.start && seconds <= self.end()
    }
}

/// Split text on explicit newlines without wrapping.
pub fn plain_text_lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

/// Word-wrap text to at most `max_chars` per line, breaking overlong words.
pub fn wrap_text(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        let mut current_len = 0usize;
        let mut had_word = false;
        for word in paragraph.split_whitespace() {
            had_word = true;
            let word_len = word.chars().count();
            if current_len > 0 {
                if current_len + 1 + word_len <= max_chars {
                    current.push(' ');
                    current.push_str(word);
                    current_len += 1 + word_len;
                    continue;
                }
                lines.push(std::mem::take(&mut current));
                current_len = 0;
            }
            if word_len <= max_chars {
                current.push_str(word);
                current_len = word_len;
                continue;
            }
            let chars: Vec<char> = word.chars().collect();
            let mut start = 0;
            while start < chars.len() {
                let remaining = chars.len() - start;
                if remaining <= max_chars {
                    current = chars[start..].iter().collect();
                    current_len = remaining;
                    break;
                }
                lines.push(chars[start..start + max_chars].iter().collect());
                start += max_chars;
            }
        }
        if !current.is_empty() {
            lines.push(current);
        } else if !had_word {
            lines.push(String::new());
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Number of monospace characters that fit in a pixel box.
pub fn text_max_chars(box_width_px: f32, font_px: f32) -> usize {
    let char_width = font_px.max(1.0) * TEXT_CHAR_WIDTH_RATIO;
    (box_width_px.max(1.0) / char_width).floor().max(1.0) as usize
}

/// Wrap text for a normalized box width at a given pixel font size.
pub fn wrap_text_to_box(text: &str, box_width_px: f32, font_px: f32) -> Vec<String> {
    wrap_text(text, text_max_chars(box_width_px, font_px))
}

/// Insert a copy of clip `index` immediately before it; returns the copy's index.
pub fn duplicate_clip_left(clips: &mut Vec<Clip>, index: usize) -> Option<usize> {
    let duplicate = clips.get(index)?.clone();
    clips.insert(index, duplicate);
    Some(index)
}

/// Total length of the timeline, in seconds.
pub fn project_duration(clips: &[Clip]) -> f64 {
    clips.iter().map(Clip::duration).sum()
}

/// Timeline/export frame rate: the highest clip target, never below the base rate.
pub fn project_fps(clips: &[Clip]) -> u32 {
    clips
        .iter()
        .map(Clip::target_fps)
        .max()
        .unwrap_or(OUTPUT_FPS)
        .max(OUTPUT_FPS)
}

/// Timeline start time of every clip, in order.
pub fn clip_starts(clips: &[Clip]) -> Vec<f64> {
    let mut starts = Vec::with_capacity(clips.len());
    let mut cursor = 0.0;
    for clip in clips {
        starts.push(cursor);
        cursor += clip.duration();
    }
    starts
}

/// Project canvas dimensions: the first clip's dimensions, rounded to even pixels.
pub fn project_dimensions(clips: &[Clip]) -> (u32, u32) {
    match clips.first() {
        Some(clip) => {
            let width = clip.info.width.max(2) & !1;
            let height = clip.info.height.max(2) & !1;
            (width, height)
        }
        None => (1280, 720),
    }
}

/// Small raw preview frame resolution that fits within 640x360.
pub fn preview_dimensions(width: u32, height: u32) -> (u32, u32) {
    let width = f64::from(width.max(2));
    let height = f64::from(height.max(2));
    let scale = (f64::from(PREVIEW_MAX_WIDTH) / width).min(f64::from(PREVIEW_MAX_HEIGHT) / height);
    let preview_width = ((width * scale).round() as u32).max(2) & !1;
    let preview_height = ((height * scale).round() as u32).max(2) & !1;
    (preview_width, preview_height)
}

/// Identity of a rendered smooth-motion preview cache file. The key contains
/// every video setting the cached frames depend on; overlays, volume and audio
/// options stay live and are deliberately excluded.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RenderCacheKey {
    version: u32,
    path: PathBuf,
    in_bits: u64,
    out_bits: u64,
    speed_bits: u64,
    source_fps_bits: u64,
    source_duration_bits: u64,
    smooth_motion: bool,
    frame_multiplier: u8,
    project_fps: u32,
    preview_width: u32,
    preview_height: u32,
}

impl RenderCacheKey {
    pub fn file_name(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        format!("{:016x}.mp4", hasher.finish())
    }
}

/// Cache files for rendered smooth-motion preview clips.
pub type RenderCache = HashMap<RenderCacheKey, PathBuf>;

/// Cache key for `clip` in the context of the whole timeline. Includes the
/// project fps and preview canvas so timeline-wide changes invalidate it.
pub fn render_cache_key(clip: &Clip, clips: &[Clip]) -> RenderCacheKey {
    let (project_width, project_height) = project_dimensions(clips);
    let (preview_width, preview_height) = preview_dimensions(project_width, project_height);
    let source_fps = if clip.info.fps.is_finite() {
        clip.info.fps
    } else {
        0.0
    };
    RenderCacheKey {
        version: RENDER_CACHE_VERSION,
        path: clip.info.path.clone(),
        in_bits: clip.in_point.to_bits(),
        out_bits: clip.out_point.to_bits(),
        speed_bits: clip.speed_factor().to_bits(),
        source_fps_bits: source_fps.to_bits(),
        source_duration_bits: clip.info.duration.to_bits(),
        smooth_motion: clip.smooth_motion,
        frame_multiplier: clip.frame_multiplier_factor() as u8,
        project_fps: project_fps(clips),
        preview_width,
        preview_height,
    }
}

/// Reorder a clip to its new final index.
pub fn move_clip(clips: &mut Vec<Clip>, from: usize, to: usize) {
    if from >= clips.len() || to >= clips.len() || from == to {
        return;
    }
    let clip = clips.remove(from);
    clips.insert(to, clip);
}

/// Split the clip under `timeline_time` into two clips at that point.
/// Returns the new right-hand clip's index, or `None` when the playhead is
/// outside every clip or too close to an edge to leave a usable piece.
pub fn split_clip_at(clips: &mut Vec<Clip>, timeline_time: f64) -> Option<usize> {
    let mut cursor = 0.0;
    for index in 0..clips.len() {
        let duration = clips[index].duration();
        let local = timeline_time - cursor;
        if timeline_time >= cursor && timeline_time <= cursor + duration {
            if local <= MIN_CLIP_DURATION || local >= duration - MIN_CLIP_DURATION {
                return None;
            }
            let source_split = clips[index].in_point + local * clips[index].speed_factor();
            let mut left = clips[index].clone();
            left.out_point = source_split;
            left.fade_in = left.fade_in.min(left.duration());
            left.fade_out = 0.0;
            let mut right = clips[index].clone();
            right.in_point = source_split;
            right.fade_in = 0.0;
            right.fade_out = right.fade_out.min(right.duration());
            clips[index] = left;
            clips.insert(index + 1, right);
            return Some(index + 1);
        }
        cursor += duration;
    }
    None
}

/// True when the playhead is strictly inside the given clip.
pub fn can_cut_clip(clips: &[Clip], index: usize, timeline_time: f64) -> bool {
    let Some(clip) = clips.get(index) else {
        return false;
    };
    let starts = clip_starts(clips);
    let start = starts[index];
    timeline_time > start + MIN_CLIP_DURATION
        && timeline_time < start + clip.duration() - MIN_CLIP_DURATION
}

/// Keep overlays inside the timeline after edits shorten it.
pub fn clamp_overlays(overlays: &mut [Overlay], total: f64) {
    let total = total.max(0.01);
    for overlay in overlays {
        let min_duration = MIN_OVERLAY_DURATION.min(total);
        overlay.duration = overlay.duration.clamp(min_duration, total);
        overlay.start = overlay
            .start
            .clamp(0.0, (total - overlay.duration).max(0.0));
        overlay.duration = overlay
            .duration
            .min((total - overlay.start).max(min_duration));
    }
}

/// Quality presets for the single-pass export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    High,
    Balanced,
    Compact,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::High, Self::Balanced, Self::Compact];

    pub const fn label(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Balanced => "balanced",
            Self::Compact => "compact",
        }
    }

    pub const fn crf(self) -> u32 {
        match self {
            Self::High => 18,
            Self::Balanced => 22,
            Self::Compact => 27,
        }
    }
}

/// Everything needed to render the timeline in one ffmpeg pass.
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub clips: Vec<Clip>,
    pub overlays: Vec<Overlay>,
    pub width: u32,
    pub height: u32,
    pub format: VideoFormat,
    pub quality: Quality,
    pub output: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub output: PathBuf,
    pub size_bytes: u64,
    pub duration_seconds: u64,
    pub width: u32,
    pub height: u32,
    pub format: VideoFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportStop {
    Failed(String),
    Cancelled,
}

/// Suggested output filename based on the first clip.
pub fn suggested_output_name(clips: &[Clip], format: VideoFormat) -> String {
    let stem = clips
        .first()
        .and_then(|clip| clip.info.path.file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "timeline".to_owned());
    format!("{stem}-edited.{}", format.extension())
}

/// Locate a font file for ffmpeg's `drawtext`.
pub fn find_font() -> Option<PathBuf> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/TTF/Hack-Regular.ttf",
        "/usr/share/fonts/hack/Hack-Regular.ttf",
        "/usr/share/fonts/truetype/hack/Hack-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    ];
    if let Some(path) = CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
    {
        return Some(path);
    }
    let output = Command::new("fc-match")
        .args(["-f", "%{file}", "Hack"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    path.is_file().then_some(path)
}

/// Decode one raw RGBA frame for the preview canvas. Audio is ignored.
pub fn render_preview_frame(
    clip: &Clip,
    local_time: f64,
    project_width: u32,
    project_height: u32,
) -> Result<PreviewFrame, String> {
    let (width, height) = preview_dimensions(project_width, project_height);
    let latest = (clip.out_point - 0.04).max(clip.in_point);
    let local_time = local_time.clamp(0.0, clip.duration());
    let seek = (clip.in_point + local_time * clip.speed_factor()).min(latest);
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1"
    );
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .arg("-ss")
        .arg(format!("{seek:.3}"))
        .arg("-i")
        .arg(&clip.info.path)
        .args(["-an", "-frames:v", "1", "-vf"])
        .arg(filter)
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .output()
        .map_err(|err| format!("Could not run ffmpeg for the preview: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = last_nonempty_line(&stderr).unwrap_or("ffmpeg could not decode a frame");
        return Err(format!("Preview failed: {reason}"));
    }
    let expected = width as usize * height as usize * 4;
    if output.stdout.len() < expected {
        return Err("Preview failed: ffmpeg returned an incomplete frame.".to_owned());
    }
    Ok(PreviewFrame {
        width,
        height,
        rgba: output.stdout[..expected].to_vec(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A running ffmpeg process producing raw RGBA playback frames on stdout.
pub struct VideoPlayback {
    pub child: Arc<Mutex<Child>>,
    pub stdout: ChildStdout,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// The ffmpeg decode pipeline and the audio player it feeds.
pub struct PlaybackAudio {
    pub ffmpeg: Arc<Mutex<Child>>,
    pub player: Arc<Mutex<Child>>,
}

impl PlaybackAudio {
    pub fn kill(&self) {
        kill_process(&self.ffmpeg);
        kill_process(&self.player);
    }
}

/// Audio decode pipeline spawned ahead of playback so the pipe starts filling
/// while the video renders its first frame. Calling `start` launches the
/// system player, which then reads the prebuffered audio from the beginning.
pub struct PendingPlaybackAudio {
    ffmpeg: Arc<Mutex<Child>>,
    stdout: Option<ChildStdout>,
}

impl PendingPlaybackAudio {
    pub fn start(mut self) -> Result<PlaybackAudio, String> {
        let Some(mut player_command) = audio_player_command() else {
            kill_process(&self.ffmpeg);
            return Err("Could not find an audio player for playback.".to_owned());
        };
        let Some(stdout) = self.stdout.take() else {
            kill_process(&self.ffmpeg);
            return Err("Could not read playback audio.".to_owned());
        };
        player_command
            .stdin(Stdio::from(stdout))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match player_command.spawn() {
            Ok(player) => Ok(PlaybackAudio {
                ffmpeg: self.ffmpeg,
                player: Arc::new(Mutex::new(player)),
            }),
            Err(err) => {
                kill_process(&self.ffmpeg);
                Err(format!("Could not start the audio player: {err}"))
            }
        }
    }

    pub fn kill(&self) {
        kill_process(&self.ffmpeg);
    }
}

fn kill_process(child: &Arc<Mutex<Child>>) {
    if let Ok(mut child) = child.lock() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Append the frame-rate stage for a clip. Smooth clips interpolate to their
/// own target first, then align to the project rate; other clips only resample
/// to the project rate.
fn append_video_rate_filter(filter: &mut String, clip: &Clip, project_fps: u32) {
    if clip.smooth_motion {
        filter.push_str(&format!(
            ",minterpolate=fps={}:{MINTERPOLATE_OPTIONS}",
            clip.target_fps()
        ));
    }
    filter.push_str(&format!(",fps={project_fps}"));
}

/// Clips from `start_time` to the end, as
/// `(clip index, source seek, source duration, timeline duration)`.
fn playback_segments(clips: &[Clip], start_time: f64) -> Vec<(usize, f64, f64, f64)> {
    let start_time = start_time.max(0.0);
    let mut cursor = 0.0;
    let mut start = None;
    for (index, clip) in clips.iter().enumerate() {
        let duration = clip.duration();
        if start_time < cursor + duration || index + 1 == clips.len() {
            start = Some((index, (start_time - cursor).clamp(0.0, duration)));
            break;
        }
        cursor += duration;
    }
    let Some((first, offset)) = start else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    for (index, clip) in clips.iter().enumerate().skip(first) {
        let speed = clip.speed_factor();
        let source_seek = if index == first {
            (clip.in_point + offset * speed).min(clip.out_point)
        } else {
            clip.in_point
        };
        let source_duration = (clip.out_point - source_seek).max(0.0);
        if source_duration > 1e-6 {
            segments.push((index, source_seek, source_duration, source_duration / speed));
        }
    }
    segments
}

/// Start preview playback, using rendered cache files for smooth-motion clips
/// whose key is present and on disk. Other clips run through the live filter
/// graph as before; overlays stay on the UI side.
pub fn spawn_video_playback_cached(
    clips: &[Clip],
    start_time: f64,
    project_width: u32,
    project_height: u32,
    render_cache: &RenderCache,
) -> Result<VideoPlayback, String> {
    let segments = playback_segments(clips, start_time);
    if segments.is_empty() {
        return Err("Nothing to play on the timeline.".to_owned());
    }
    let (width, height) = preview_dimensions(project_width, project_height);
    let project_fps = project_fps(clips);
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-nostats"]);
    let mut parts = Vec::with_capacity(segments.len() + 1);
    for (index, (clip_index, seek, source_duration, timeline_duration)) in
        segments.iter().enumerate()
    {
        let clip = &clips[*clip_index];
        let cache_path = if clip.smooth_motion {
            let key = render_cache_key(clip, clips);
            render_cache
                .get(&key)
                .filter(|path| path.is_file())
                .map(PathBuf::as_path)
        } else {
            None
        };
        if let Some(cache_path) = cache_path {
            let speed = clip.speed_factor();
            let offset = ((*seek - clip.in_point) / speed).max(0.0);
            command
                .arg("-ss")
                .arg(format!("{offset:.4}"))
                .arg("-t")
                .arg(format!("{timeline_duration:.4}"))
                .arg("-i")
                .arg(cache_path);
            let filter = format!(
                "[{index}:v]trim=duration={timeline_duration:.4},setpts=PTS-STARTPTS,fps={project_fps},scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1[v{index}]"
            );
            parts.push(filter);
        } else {
            command
                .arg("-ss")
                .arg(format!("{seek:.4}"))
                .arg("-t")
                .arg(format!("{source_duration:.4}"))
                .arg("-i")
                .arg(&clip.info.path);
            let speed = clip.speed_factor();
            // Scale before live minterpolate so the fallback still runs on the
            // preview canvas instead of full source resolution.
            let mut filter = format!(
                "[{index}:v]trim=duration={source_duration:.4},setpts=(PTS-STARTPTS)/{speed:.6},scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1"
            );
            append_video_rate_filter(&mut filter, clip, project_fps);
            filter.push_str(&format!("[v{index}]"));
            parts.push(filter);
        }
    }
    let inputs: String = (0..segments.len())
        .map(|index| format!("[v{index}]"))
        .collect();
    parts.push(format!("{inputs}concat=n={}:v=1:a=0[vout]", segments.len()));
    command
        .arg("-filter_complex")
        .arg(parts.join(";"))
        .arg("-map")
        .arg("[vout]")
        .args(["-an", "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|err| format!("Could not start playback: {err}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not read playback frames.".to_owned())?;
    Ok(VideoPlayback {
        child: Arc::new(Mutex::new(child)),
        stdout,
        width,
        height,
        fps: project_fps,
    })
}

/// Prepare timeline audio from `start_time` through a system player. The
/// decoder starts filling its pipe immediately; call `start` on the result
/// when playback actually begins.
pub fn prepare_audio_playback(
    clips: &[Clip],
    start_time: f64,
) -> Result<Option<PendingPlaybackAudio>, String> {
    let segments = playback_segments(clips, start_time);
    let audible = segments.iter().any(|(index, _, _, _)| {
        let clip = &clips[*index];
        clip.info.has_audio && clip.effective_volume() > 0.0
    });
    if !audible {
        return Ok(None);
    }
    if audio_player_command().is_none() {
        return Ok(None);
    }
    let graph = build_audio_playback_graph(clips, &segments);
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-nostats"]);
    for (clip_index, seek, source_duration, _) in &segments {
        command
            .arg("-ss")
            .arg(format!("{seek:.4}"))
            .arg("-t")
            .arg(format!("{source_duration:.4}"))
            .arg("-i")
            .arg(&clips[*clip_index].info.path);
    }
    command
        .arg("-filter_complex")
        .arg(graph)
        .arg("-map")
        .arg("[aout]")
        .args(["-vn", "-f", "s16le", "-ar", "48000", "-ac", "2", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut ffmpeg = command
        .spawn()
        .map_err(|err| format!("Could not start playback audio: {err}"))?;
    let Some(stdout) = ffmpeg.stdout.take() else {
        let _ = ffmpeg.kill();
        let _ = ffmpeg.wait();
        return Err("Could not read playback audio.".to_owned());
    };
    Ok(Some(PendingPlaybackAudio {
        ffmpeg: Arc::new(Mutex::new(ffmpeg)),
        stdout: Some(stdout),
    }))
}

/// Append the chain that changes audio speed while respecting `keep_pitch`.
fn append_speed_audio_filter(audio: &mut String, clip: &Clip) {
    let speed = clip.speed_factor();
    if (speed - 1.0).abs() <= 1e-6 {
        return;
    }
    if clip.keep_pitch {
        for factor in atempo_factors(speed) {
            audio.push_str(&format!(",atempo={factor:.6}"));
        }
    } else {
        // Normalize the rate first so `asetrate` changes duration and pitch predictably.
        audio.push_str(&format!(
            ",aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,asetrate={:.0},aresample=48000",
            (48000.0 * speed).round().max(1.0)
        ));
    }
}

fn atempo_factors(speed: f64) -> Vec<f64> {
    let mut remaining = speed.clamp(MIN_CLIP_SPEED, MAX_CLIP_SPEED);
    let mut factors = Vec::new();
    while remaining > 2.0 + 1e-9 {
        factors.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 - 1e-9 {
        factors.push(0.5);
        remaining /= 0.5;
    }
    if (remaining - 1.0).abs() > 1e-6 {
        factors.push(remaining);
    }
    factors
}

fn build_audio_playback_graph(clips: &[Clip], segments: &[(usize, f64, f64, f64)]) -> String {
    let mut parts = Vec::with_capacity(segments.len() + 1);
    for (index, (clip_index, seek, source_duration, timeline_duration)) in
        segments.iter().enumerate()
    {
        let clip = &clips[*clip_index];
        if clip.info.has_audio {
            let volume = clip.effective_volume().clamp(0.0, 4.0);
            let speed = clip.speed_factor();
            let offset = ((*seek - clip.in_point) / speed).max(0.0);
            let fade_in = (clip.fade_in - offset).max(0.0);
            let (fade_in, fade_out) = clamp_fades(*timeline_duration, fade_in, clip.fade_out);
            let mut audio =
                format!("[{index}:a]atrim=duration={source_duration:.4},asetpts=PTS-STARTPTS");
            append_speed_audio_filter(&mut audio, clip);
            audio.push_str(&format!(",volume={volume:.4}"));
            if fade_in > 0.001 {
                audio.push_str(&format!(",afade=t=in:st=0:d={fade_in:.4}"));
            }
            if fade_out > 0.001 {
                audio.push_str(&format!(
                    ",afade=t=out:st={:.4}:d={fade_out:.4}",
                    (*timeline_duration - fade_out).max(0.0)
                ));
            }
            audio.push_str(&format!(
                ",aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad=whole_dur={timeline_duration:.4},atrim=duration={timeline_duration:.4}[a{index}]"
            ));
            parts.push(audio);
        } else {
            parts.push(format!(
                "anullsrc=r=48000:cl=stereo,atrim=duration={timeline_duration:.4},asetpts=PTS-STARTPTS[a{index}]"
            ));
        }
    }
    let inputs: String = (0..segments.len())
        .map(|index| format!("[a{index}]"))
        .collect();
    parts.push(format!("{inputs}concat=n={}:v=0:a=1[aout]", segments.len()));
    parts.join(";")
}

fn audio_player_command() -> Option<Command> {
    if program_on_path("pw-play") {
        let mut command = Command::new("pw-play");
        command.args([
            "--raw",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--format",
            "s16",
            "-",
        ]);
        return Some(command);
    }
    if program_on_path("paplay") {
        let mut command = Command::new("paplay");
        command.args(["--raw", "--rate=48000", "--channels=2", "--format=s16le"]);
        return Some(command);
    }
    if program_on_path("aplay") {
        let mut command = Command::new("aplay");
        command.args(["-q", "-f", "S16_LE", "-r", "48000", "-c", "2", "-t", "raw"]);
        return Some(command);
    }
    None
}

fn program_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .any(|path| {
            fs::metadata(&path)
                .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Render one smooth-motion clip to a preview cache file at the timeline's
/// project fps and preview canvas size. Audio and overlays are not baked in.
pub fn render_clip_cache(
    clip: &Clip,
    project_fps: u32,
    width: u32,
    height: u32,
    output: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<(), ExportStop> {
    if !clip.smooth_motion {
        return Err(ExportStop::Failed(
            "Smooth motion is off for this clip.".to_owned(),
        ));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(ExportStop::Cancelled);
    }
    let in_point = clip.in_point.max(0.0);
    let out_point = clip.out_point.min(clip.info.duration).max(in_point);
    let source_duration = (out_point - in_point).max(0.0);
    if source_duration <= 1e-6 {
        return Err(ExportStop::Failed(
            "The clip has no source frames to render.".to_owned(),
        ));
    }
    let speed = clip.speed_factor();
    let duration = source_duration / speed;
    let filter = format!(
        "[0:v]trim=start={in_point:.4}:end={out_point:.4},setpts=(PTS-STARTPTS)/{speed:.6},minterpolate=fps={}:{MINTERPOLATE_OPTIONS},fps={project_fps},scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1[vout]",
        clip.target_fps()
    );
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-nostats", "-y"]);
    command.arg("-i").arg(&clip.info.path);
    command.arg("-filter_complex").arg(filter);
    command
        .arg("-map")
        .arg("[vout]")
        .args([
            "-an", "-c:v", "libx264", "-preset", "veryfast", "-crf", "16",
        ])
        .args(["-pix_fmt", "yuv420p", "-r", &project_fps.to_string()])
        .args(["-g", &project_fps.to_string()])
        .args(["-progress", "pipe:1", "-f", "mp4"])
        .arg(output);
    let result = run_ffmpeg_progress(&mut command, duration, cancel, on_progress);
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

/// Create a private temp directory for this session's rendered preview clips.
pub fn create_render_cache_dir() -> Result<PathBuf, String> {
    let dir = unique_temp_dir_with_label("render");
    fs::create_dir_all(&dir)
        .map_err(|err| format!("Could not create a preview cache folder: {err}"))?;
    Ok(dir)
}

/// Render the whole timeline in a single ffmpeg pass.
pub fn export_with_progress(
    request: &ExportRequest,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<ExportOutcome, ExportStop> {
    if request.clips.is_empty() {
        return Err(ExportStop::Failed("Add at least one clip.".to_owned()));
    }
    let duration = project_duration(&request.clips);
    if duration <= 0.0 {
        return Err(ExportStop::Failed(
            "The timeline is empty: every clip has zero length.".to_owned(),
        ));
    }
    if let Some(parent) = request.output.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(ExportStop::Failed(format!(
            "The folder `{}` does not exist.",
            parent.display()
        )));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(ExportStop::Cancelled);
    }

    let tmp_dir = unique_temp_dir();
    fs::create_dir_all(&tmp_dir)
        .map_err(|err| ExportStop::Failed(format!("Could not create a temp folder: {err}")))?;
    let result = export_inner(request, duration, &tmp_dir, cancel, on_progress);
    let _ = fs::remove_dir_all(&tmp_dir);
    if result.is_err() {
        let _ = fs::remove_file(&request.output);
    }
    result
}

fn export_inner(
    request: &ExportRequest,
    duration: f64,
    tmp_dir: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<ExportOutcome, ExportStop> {
    let project_fps = project_fps(&request.clips);
    let (graph, has_audio, video_label) =
        build_filter_graph(request, tmp_dir).map_err(ExportStop::Failed)?;

    let mut command = Command::new("ffmpeg");
    command
        .current_dir(tmp_dir)
        .args(["-hide_banner", "-loglevel", "error", "-nostats", "-y"]);
    for clip in &request.clips {
        command.arg("-i").arg(&clip.info.path);
    }
    command.arg("-filter_complex").arg(graph);
    command.arg("-map").arg(format!("[{video_label}]"));
    if has_audio {
        command.arg("-map").arg("[aout]");
    }
    command.args([
        "-c:v",
        "libx264",
        "-preset",
        "medium",
        "-crf",
        &request.quality.crf().to_string(),
        "-pix_fmt",
        "yuv420p",
        "-r",
        &project_fps.to_string(),
    ]);
    if has_audio {
        command.args(["-c:a", "aac", "-b:a", "192k"]);
    }
    if request.format == VideoFormat::Mp4 {
        command.args(["-movflags", "+faststart"]);
    }
    command.args(["-progress", "pipe:1", "-f", request.format.muxer()]);
    command.arg(&request.output);

    run_ffmpeg_progress(&mut command, duration, cancel, on_progress)?;

    let size_bytes = fs::metadata(&request.output)
        .map(|meta| meta.len())
        .map_err(|err| {
            ExportStop::Failed(format!("ffmpeg did not produce an output file: {err}"))
        })?;
    Ok(ExportOutcome {
        output: request.output.clone(),
        size_bytes,
        duration_seconds: duration.round().max(0.0) as u64,
        width: request.width,
        height: request.height,
        format: request.format,
    })
}

/// Build `-filter_complex` and write any text overlay files into `tmp_dir`.
/// Returns the graph, whether an audio track is present, and the final video label.
fn build_filter_graph(
    request: &ExportRequest,
    tmp_dir: &Path,
) -> Result<(String, bool, String), String> {
    let width = request.width.max(2);
    let height = request.height.max(2);
    let project_fps = project_fps(&request.clips);
    let has_audio = request.clips.iter().any(|clip| clip.info.has_audio);
    let mut parts: Vec<String> = Vec::with_capacity(request.clips.len() * 2 + 2);

    for (index, clip) in request.clips.iter().enumerate() {
        let in_point = clip.in_point.max(0.0);
        let out_point = clip.out_point.min(clip.info.duration).max(in_point);
        let speed = clip.speed_factor();
        let source_duration = (out_point - in_point).max(0.0);
        let clip_duration = source_duration / speed;
        let mut video = format!(
            "[{index}:v]trim=start={in_point:.4}:end={out_point:.4},setpts=(PTS-STARTPTS)/{speed:.6}"
        );
        append_video_rate_filter(&mut video, clip, project_fps);
        video.push_str(&format!(
            ",scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1[v{index}]"
        ));
        parts.push(video);
        if has_audio {
            let volume = clip.effective_volume().clamp(0.0, 4.0);
            let (fade_in, fade_out) = clamp_fades(clip_duration, clip.fade_in, clip.fade_out);
            if clip.info.has_audio {
                let mut audio = format!(
                    "[{index}:a]atrim=start={in_point:.4}:end={out_point:.4},asetpts=PTS-STARTPTS"
                );
                append_speed_audio_filter(&mut audio, clip);
                audio.push_str(&format!(",volume={volume:.4}"));
                if fade_in > 0.001 {
                    audio.push_str(&format!(",afade=t=in:st=0:d={fade_in:.4}"));
                }
                if fade_out > 0.001 {
                    audio.push_str(&format!(
                        ",afade=t=out:st={:.4}:d={fade_out:.4}",
                        (clip_duration - fade_out).max(0.0)
                    ));
                }
                audio.push_str(&format!(
                    ",aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad=whole_dur={clip_duration:.4},atrim=duration={clip_duration:.4}[a{index}]"
                ));
                parts.push(audio);
            } else {
                parts.push(format!(
                    "anullsrc=r=48000:cl=stereo,atrim=duration={clip_duration:.4},asetpts=PTS-STARTPTS[a{index}]"
                ));
            }
        }
    }

    let mut concat_inputs = String::new();
    for index in 0..request.clips.len() {
        concat_inputs.push_str(&format!("[v{index}]"));
        if has_audio {
            concat_inputs.push_str(&format!("[a{index}]"));
        }
    }
    if has_audio {
        parts.push(format!(
            "{concat_inputs}concat=n={}:v=1:a=1[vcat][aout]",
            request.clips.len()
        ));
    } else {
        parts.push(format!(
            "{concat_inputs}concat=n={}:v=1:a=0[vcat]",
            request.clips.len()
        ));
    }

    let mut current_label = "vcat".to_owned();
    let mut text_font: Option<String> = None;
    for (index, overlay) in request.overlays.iter().enumerate() {
        if overlay.duration <= 0.0 {
            continue;
        }
        let enable = format!(
            "enable='between(t,{:.4},{:.4})'",
            overlay.start.max(0.0),
            overlay.end()
        );
        let filter = match &overlay.kind {
            OverlayKind::Box {
                x,
                y,
                width: box_width,
                height: box_height,
            } => {
                let x = (f64::from(*x) * f64::from(width))
                    .round()
                    .clamp(0.0, f64::from(width));
                let y = (f64::from(*y) * f64::from(height))
                    .round()
                    .clamp(0.0, f64::from(height));
                let w = (f64::from(*box_width) * f64::from(width))
                    .round()
                    .clamp(1.0, f64::from(width) - x);
                let h = (f64::from(*box_height) * f64::from(height))
                    .round()
                    .clamp(1.0, f64::from(height) - y);
                format!("drawbox=x={x:.0}:y={y:.0}:w={w:.0}:h={h:.0}:color=black:t=fill:{enable}")
            }
            OverlayKind::Text {
                text,
                x,
                y,
                size,
                width: box_width,
                wrap,
            } => {
                let trimmed = text.trim_end();
                if trimmed.is_empty() {
                    continue;
                }
                if text_font.is_none() {
                    let font = find_font().ok_or_else(|| {
                        "Could not find a system font for text overlays.".to_owned()
                    })?;
                    text_font = Some(escape_filter_value(&font.to_string_lossy()));
                }
                let font = text_font.as_deref().unwrap_or_default();
                let font_size = (f64::from(*size) * f64::from(height))
                    .round()
                    .clamp(8.0, f64::from(height) * 2.0);
                let lines = if *wrap {
                    wrap_text_to_box(
                        trimmed,
                        (*box_width * width as f32).max(1.0),
                        font_size as f32,
                    )
                } else {
                    plain_text_lines(trimmed)
                };
                let border = (font_size / 12.0).round().max(1.0);
                let x = (f64::from(*x) * f64::from(width))
                    .round()
                    .clamp(0.0, f64::from(width));
                let y = (f64::from(*y) * f64::from(height))
                    .round()
                    .clamp(0.0, f64::from(height));
                let line_height = font_size * f64::from(TEXT_LINE_HEIGHT_RATIO);
                let mut draw_filters = Vec::new();
                for (line_index, line) in lines.iter().enumerate() {
                    if line.trim_end().is_empty() {
                        continue;
                    }
                    let file_name = format!("text_{index}_{line_index}.txt");
                    fs::write(tmp_dir.join(&file_name), line)
                        .map_err(|err| format!("Could not prepare text overlay: {err}"))?;
                    let line_y = (y + line_index as f64 * line_height)
                        .round()
                        .clamp(0.0, f64::from(height));
                    draw_filters.push(format!(
                        "drawtext=fontfile={font}:textfile={file_name}:fontsize={font_size:.0}:fontcolor=white:borderw={border:.0}:bordercolor=black:x={x:.0}:y={line_y:.0}:{enable}"
                    ));
                }
                if draw_filters.is_empty() {
                    continue;
                }
                draw_filters.join(",")
            }
        };
        let next_label = format!("ov{index}");
        parts.push(format!("[{current_label}]{filter}[{next_label}]"));
        current_label = next_label;
    }

    Ok((parts.join(";"), has_audio, current_label))
}

fn escape_filter_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | ':' | '\'' | ',' | ';' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn clamp_fades(duration: f64, fade_in: f64, fade_out: f64) -> (f64, f64) {
    let mut fade_in = fade_in.clamp(0.0, duration);
    let mut fade_out = fade_out.clamp(0.0, duration);
    if fade_in + fade_out > duration && fade_in + fade_out > 0.0 {
        let scale = duration / (fade_in + fade_out);
        fade_in *= scale;
        fade_out *= scale;
    }
    (fade_in, fade_out)
}

fn run_ffmpeg_progress(
    command: &mut Command,
    duration: f64,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<(), ExportStop> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ExportStop::Cancelled);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| ExportStop::Failed(format!("Could not run ffmpeg: {err}")))?;
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buffer = String::new();
            let _ = stderr.read_to_string(&mut buffer);
            buffer
        })
    });

    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            let Ok(line) = line else {
                break;
            };
            let seconds = line
                .strip_prefix("out_time_us=")
                .or_else(|| line.strip_prefix("out_time_ms="))
                .and_then(|value| value.trim().parse::<f64>().ok())
                .map(|micros| micros / 1_000_000.0);
            if let Some(seconds) = seconds {
                if duration > 0.0 {
                    on_progress((seconds / duration).clamp(0.0, 1.0) as f32);
                }
            } else if line.starts_with("progress=end") {
                on_progress(1.0);
            }
        }
    }
    if cancelled || cancel.load(Ordering::Relaxed) {
        cancelled = true;
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|err| ExportStop::Failed(format!("Could not wait for ffmpeg: {err}")))?;
    let stderr = stderr_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    if cancelled || cancel.load(Ordering::Relaxed) {
        return Err(ExportStop::Cancelled);
    }
    if !status.success() {
        let reason = last_nonempty_line(&stderr).unwrap_or("ffmpeg exited with an error");
        return Err(ExportStop::Failed(format!("ffmpeg failed: {reason}")));
    }
    Ok(())
}

fn unique_temp_dir() -> PathBuf {
    unique_temp_dir_with_label("editor")
}

fn unique_temp_dir_with_label(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("lmt-{label}-{}-{nanos}", std::process::id()))
}

fn last_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lmt-editor-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir can be created");
        dir
    }

    fn make_clip(dir: &Path, name: &str, color: &str, has_audio: bool) -> Clip {
        let path = dir.join(name);
        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("color=c={color}:s=320x180:r=30:d=2"),
        ];
        if has_audio {
            args.extend([
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "sine=frequency=440:duration=2".into(),
            ]);
        }
        args.extend([
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ]);
        if has_audio {
            args.extend(["-c:a".into(), "aac".into(), "-shortest".into()]);
        }
        args.push(path.to_string_lossy().into_owned());
        let status = Command::new("ffmpeg")
            .args(&args)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "fixture generating ffmpeg call failed");
        Clip::new(crate::video::probe_video(&path).expect("fixture probes"))
    }

    fn fake_clip(name: &str, duration: f64) -> Clip {
        Clip::new(VideoInfo {
            path: PathBuf::from(name),
            width: 320,
            height: 180,
            duration,
            format_label: "MP4".to_owned(),
            original_format: Some(VideoFormat::Mp4),
            has_audio: true,
            fps: 30.0,
            size_bytes: 1_000,
        })
    }

    fn spawn_video_playback(
        clips: &[Clip],
        start_time: f64,
        project_width: u32,
        project_height: u32,
    ) -> Result<VideoPlayback, String> {
        spawn_video_playback_cached(
            clips,
            start_time,
            project_width,
            project_height,
            &RenderCache::new(),
        )
    }

    fn exported_audio_frequency(path: &Path) -> f64 {
        let output = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(path)
            .args(["-vn", "-f", "s16le", "-ac", "1", "-ar", "48000", "pipe:1"])
            .output()
            .expect("ffmpeg extracts audio");
        assert!(
            output.status.success(),
            "audio extraction failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let samples: Vec<i16> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes))
            .collect();
        let start = samples.len() / 5;
        let len = 24_000.min(samples.len().saturating_sub(start));
        assert!(len > 1_000, "not enough decoded audio");
        let window = &samples[start..start + len];
        let crossings = window
            .windows(2)
            .filter(|pair| (pair[0] < 0) != (pair[1] < 0))
            .count();
        crossings as f64 * 0.5 * 48_000.0 / len as f64
    }

    fn frame_pixel(frame: &PreviewFrame, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * frame.width + x) * 4) as usize;
        [
            frame.rgba[index],
            frame.rgba[index + 1],
            frame.rgba[index + 2],
            frame.rgba[index + 3],
        ]
    }

    #[test]
    fn timeline_helpers_trim_and_reorder() {
        let dir = temp_dir("model");
        let mut red = make_clip(&dir, "red.mp4", "red", true);
        let green = make_clip(&dir, "green.mp4", "green", false);
        let mut clips = vec![red.clone(), green.clone()];
        assert!((project_duration(&clips) - 4.0).abs() < 0.05);
        assert_eq!(clip_starts(&clips), vec![0.0, 2.0]);
        assert_eq!(project_dimensions(&clips), (320, 180));

        red.set_in_point(0.5);
        red.set_out_point(1.25);
        assert!((red.duration() - 0.75).abs() < 1e-9);
        red.set_in_point(5.0);
        assert!((red.out_point - red.in_point - MIN_CLIP_DURATION).abs() < 1e-9);

        move_clip(&mut clips, 0, 1);
        assert_eq!(clips[0].info.file_name(), "green.mp4");
        assert_eq!(clips[1].info.file_name(), "red.mp4");

        let mut overlays = vec![Overlay::new_box(1.0, 3.0), Overlay::new_text(2.5, 2.0)];
        clamp_overlays(&mut overlays, 1.5);
        assert!(overlays.iter().all(|overlay| overlay.end() <= 1.5 + 1e-9));
        assert!(
            overlays
                .iter()
                .all(|overlay| overlay.duration >= MIN_OVERLAY_DURATION)
        );

        // Splitting at the playhead keeps total length and trims fades to the outer ends.
        let mut split_clips = vec![red.clone(), green.clone()];
        let original_total = project_duration(&split_clips);
        assert_eq!(split_clip_at(&mut split_clips, 0.05), None);
        assert_eq!(split_clip_at(&mut split_clips, 1.0), Some(2));
        assert!((project_duration(&split_clips) - original_total).abs() < 1e-9);
        assert!((split_clips[1].out_point - split_clips[2].in_point).abs() < 1e-9);
        assert!(can_cut_clip(&split_clips, 2, 1.5));
        assert!(!can_cut_clip(&split_clips, 2, 1.0));

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn clip_speed_scales_timeline_trim_and_audio_filters() {
        let mut clip = fake_clip("a.mp4", 4.0);
        assert_eq!(clip.speed_factor(), 1.0);
        assert!(clip.keep_pitch);
        clip.set_speed(2.0);
        assert!((clip.duration() - 2.0).abs() < 1e-9);

        clip.set_in_point(1.0);
        clip.set_out_point(3.0);
        assert!((clip.duration() - 1.0).abs() < 1e-9);
        // Minimum trim span scales with speed so the timeline clip stays at least 0.1s.
        clip.set_out_point(1.1);
        assert!((clip.out_point - (1.0 + MIN_CLIP_DURATION * 2.0)).abs() < 1e-9);
        assert!((clip.duration() - MIN_CLIP_DURATION).abs() < 1e-9);

        let mut clips = vec![clip.clone(), fake_clip("b.mp4", 2.0)];
        let total = project_duration(&clips);
        assert_eq!(split_clip_at(&mut clips, 0.05), None);
        assert_eq!(split_clip_at(&mut clips, 0.6), Some(2));
        assert!((project_duration(&clips) - total).abs() < 1e-9);
        assert_eq!(clips[2].speed, 1.0);

        let mut fast = fake_clip("fast.mp4", 4.0);
        fast.set_speed(4.0);
        fast.keep_pitch = false;
        let mut split = vec![fast];
        assert_eq!(split_clip_at(&mut split, 0.5), Some(1));
        assert!((split[0].out_point - 2.0).abs() < 1e-9);
        assert!((split[1].in_point - 2.0).abs() < 1e-9);
        assert_eq!(split[0].speed, 4.0);
        assert!(!split[1].keep_pitch);
        assert!((project_duration(&split) - 1.0).abs() < 1e-9);

        clip.set_speed(99.0);
        assert_eq!(clip.speed_factor(), MAX_CLIP_SPEED);
        clip.set_speed(0.01);
        assert_eq!(clip.speed_factor(), MIN_CLIP_SPEED);
        clip.set_speed(f64::NAN);
        assert_eq!(clip.speed_factor(), 1.0);

        assert_eq!(atempo_factors(4.0), vec![2.0, 2.0]);
        assert_eq!(atempo_factors(0.25), vec![0.5, 0.5]);
        assert_eq!(atempo_factors(1.5), vec![1.5]);

        clip.set_speed(2.0);
        clip.keep_pitch = true;
        let mut audio = String::from("[0:a]");
        append_speed_audio_filter(&mut audio, &clip);
        assert!(audio.contains("atempo=2.000000"));
        assert!(!audio.contains("asetrate"));

        let mut audio = String::from("[0:a]");
        clip.keep_pitch = false;
        append_speed_audio_filter(&mut audio, &clip);
        assert!(audio.contains("asetrate=96000"));
        assert!(!audio.contains("atempo"));
    }

    #[test]
    fn speed_changes_playback_export_duration_and_audio_pitch() {
        let dir = temp_dir("speed");
        let mut clip = make_clip(&dir, "tone.mp4", "red", true);
        clip.set_speed(2.0);
        clip.keep_pitch = true;
        let clips = vec![clip.clone()];
        let (width, height) = project_dimensions(&clips);
        assert!((project_duration(&clips) - 1.0).abs() < 0.05);

        let segments = playback_segments(&clips, 0.5);
        assert_eq!(segments.len(), 1);
        assert!((segments[0].1 - 1.0).abs() < 1e-6);
        assert!((segments[0].2 - 1.0).abs() < 1e-6);
        assert!((segments[0].3 - 0.5).abs() < 1e-6);
        let graph = build_audio_playback_graph(&clips, &segments);
        assert!(graph.contains("atempo=2.000000"));
        assert!(!graph.contains("asetrate"));

        let mut playback =
            spawn_video_playback(&clips, 0.25, width, height).expect("speed playback starts");
        let mut frame = vec![0u8; 640 * 360 * 4];
        playback
            .stdout
            .read_exact(&mut frame)
            .expect("speed playback frame arrives");
        let index = (180 * 640 + 320) * 4;
        assert!(
            frame[index] > 200 && frame[index + 1] < 40 && frame[index + 2] < 40,
            "expected red sped-up frame"
        );
        kill_process(&playback.child);

        let cancel = AtomicBool::new(false);
        let keep_output = dir.join("keep-pitch.mp4");
        let outcome = export_with_progress(
            &ExportRequest {
                clips: clips.clone(),
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: keep_output.clone(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("keep-pitch export works");
        assert_eq!(outcome.duration_seconds, 1);
        let probed = crate::video::probe_video(&keep_output).expect("keep-pitch output probes");
        assert!(
            (probed.duration - 1.0).abs() < 0.3,
            "duration {}",
            probed.duration
        );
        assert!(probed.has_audio);
        let keep_hz = exported_audio_frequency(&keep_output);
        assert!(
            (keep_hz - 440.0).abs() < 45.0,
            "keep-pitch audio frequency {keep_hz}"
        );

        clip.keep_pitch = false;
        let pitch_output = dir.join("change-pitch.mp4");
        export_with_progress(
            &ExportRequest {
                clips: vec![clip],
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: pitch_output.clone(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("pitch-changing export works");
        let probed = crate::video::probe_video(&pitch_output).expect("pitched output probes");
        assert!(
            (probed.duration - 1.0).abs() < 0.3,
            "duration {}",
            probed.duration
        );
        assert!(probed.has_audio);
        let pitched_hz = exported_audio_frequency(&pitch_output);
        assert!(
            (pitched_hz - 880.0).abs() < 70.0,
            "pitch-changed audio frequency {pitched_hz}"
        );

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn frame_generation_targets_follow_speed_and_project_takes_the_highest() {
        let mut clip = fake_clip("a.mp4", 4.0);
        assert_eq!(clip.target_fps(), 30);
        clip.smooth_motion = true;
        assert_eq!(clip.target_fps(), 30);
        clip.frame_multiplier = 2;
        assert_eq!(clip.target_fps(), 60);
        clip.frame_multiplier = 3;
        assert_eq!(clip.target_fps(), 90);
        clip.frame_multiplier = 9;
        assert_eq!(clip.frame_multiplier_factor(), 3);
        assert_eq!(clip.target_fps(), 90);

        clip.set_speed(0.5);
        clip.frame_multiplier = 1;
        assert_eq!(clip.target_fps(), 60);
        clip.frame_multiplier = 2;
        assert_eq!(clip.target_fps(), 120);
        clip.frame_multiplier = 3;
        assert_eq!(clip.target_fps(), 180);

        clip.set_speed(2.0);
        clip.frame_multiplier = 1;
        assert_eq!(clip.target_fps(), 30);
        clip.frame_multiplier = 2;
        assert_eq!(clip.target_fps(), 30);
        clip.frame_multiplier = 3;
        assert_eq!(clip.target_fps(), 45);

        let mut plain = fake_clip("plain.mp4", 2.0);
        assert_eq!(project_fps(&[plain.clone(), clip.clone()]), 45);
        plain.smooth_motion = true;
        plain.frame_multiplier = 2;
        assert_eq!(plain.target_fps(), 60);
        assert_eq!(project_fps(&[plain.clone(), clip.clone()]), 60);
        assert_eq!(
            project_fps(&[plain.clone(), fake_clip("base.mp4", 1.0)]),
            60
        );

        let mut slow = fake_clip("slow.mp4", 2.0);
        slow.smooth_motion = true;
        slow.set_speed(0.5);
        let mut fast = fake_clip("fast.mp4", 2.0);
        fast.smooth_motion = true;
        fast.frame_multiplier = 2;
        let request = ExportRequest {
            clips: vec![slow, fast, fake_clip("off.mp4", 1.0)],
            overlays: Vec::new(),
            width: 320,
            height: 180,
            format: VideoFormat::Mp4,
            quality: Quality::Balanced,
            output: PathBuf::from("out.mp4"),
        };
        assert_eq!(project_fps(&request.clips), 60);
        let dir = temp_dir("frame-gen-graph");
        let (graph, _, _) = build_filter_graph(&request, &dir).expect("filter graph builds");
        assert!(graph.contains(
            "minterpolate=fps=60:mi_mode=mci:mc_mode=aobmc:me_mode=bilat:vsbmc=0,fps=60"
        ));
        assert!(graph.contains(
            "minterpolate=fps=60:mi_mode=mci:mc_mode=aobmc:me_mode=bilat:vsbmc=0,fps=60"
        ));
        let off_clip = &request.clips[2];
        assert!(!off_clip.smooth_motion);
        assert!(graph.contains("/1.000000,fps=60,scale=320:180"));
        assert!(!graph.contains("minterpolate=fps=30"));
        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn minterpolate_sets_project_fps_and_exported_frames() {
        let dir = temp_dir("minterpolate");
        let mut clip = make_clip(&dir, "smooth-source.mp4", "red", true);
        clip.set_out_point(1.0);
        clip.set_speed(0.5);
        clip.smooth_motion = true;
        clip.frame_multiplier = 1;
        let clips = vec![clip];
        assert_eq!(clips[0].target_fps(), 60);
        assert_eq!(project_fps(&clips), 60);
        let (width, height) = project_dimensions(&clips);
        assert_eq!(preview_dimensions(width, height), (640, 360));

        let mut playback =
            spawn_video_playback(&clips, 0.25, width, height).expect("smooth playback starts");
        assert_eq!(playback.fps, 60);
        assert_eq!((playback.width, playback.height), (640, 360));
        let mut frame = vec![0u8; 640 * 360 * 4];
        playback
            .stdout
            .read_exact(&mut frame)
            .expect("smooth playback frame arrives");
        let index = (180 * 640 + 320) * 4;
        assert!(
            frame[index] > 200 && frame[index + 1] < 40 && frame[index + 2] < 40,
            "expected red interpolated frame"
        );
        kill_process(&playback.child);

        let output = dir.join("smooth-output.mp4");
        let cancel = AtomicBool::new(false);
        let export_clips = clips.clone();
        export_with_progress(
            &ExportRequest {
                clips: export_clips,
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: output.clone(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("minterpolated export works");
        let probed = crate::video::probe_video(&output).expect("smooth output probes");
        assert!(
            (probed.fps - 60.0).abs() < 0.5,
            "expected 60 fps output, got {}",
            probed.fps
        );
        assert!(
            (probed.duration - 2.0).abs() < 0.3,
            "duration {}",
            probed.duration
        );

        // Mixed clip targets align to the project's highest target.
        let mut lower = clips[0].clone();
        lower.set_speed(1.0);
        lower.frame_multiplier = 1;
        assert_eq!(lower.target_fps(), 30);
        let mut higher = clips[0].clone();
        higher.set_speed(1.0);
        higher.frame_multiplier = 2;
        assert_eq!(higher.target_fps(), 60);
        let mixed = vec![lower, higher];
        assert_eq!(project_fps(&mixed), 60);
        let mixed_output = dir.join("mixed-output.mp4");
        export_with_progress(
            &ExportRequest {
                clips: mixed,
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: mixed_output.clone(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("mixed-target export works");
        let probed = crate::video::probe_video(&mixed_output).expect("mixed output probes");
        assert!(
            (probed.fps - 60.0).abs() < 0.5,
            "mixed export fps {}",
            probed.fps
        );
        assert!(
            (probed.duration - 2.0).abs() < 0.3,
            "mixed duration {}",
            probed.duration
        );

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn render_cache_keys_reuse_duplicates_and_invalidate_edits() {
        let mut smooth = fake_clip("smooth.mp4", 2.0);
        smooth.smooth_motion = true;
        smooth.set_out_point(1.0);
        let mut anchor = fake_clip("anchor.mp4", 2.0);
        anchor.smooth_motion = true;
        anchor.frame_multiplier = 3;
        let clips = vec![smooth.clone(), anchor.clone()];
        assert_eq!(project_fps(&clips), 90);
        let key = render_cache_key(&smooth, &clips);

        // Duplicates share the exact same rendered clip.
        let mut duplicated = clips.clone();
        let copy_index = duplicate_clip_left(&mut duplicated, 0).expect("clip duplicated");
        assert_eq!(copy_index, 0);
        assert_eq!(render_cache_key(&duplicated[0], &duplicated), key);
        assert_eq!(render_cache_key(&duplicated[1], &duplicated), key);

        // Audio controls and overlays do not change rendered video frames.
        let mut audio_only = smooth.clone();
        audio_only.volume = 0.4;
        audio_only.muted = true;
        audio_only.fade_in = 0.2;
        audio_only.fade_out = 0.3;
        audio_only.keep_pitch = false;
        assert_eq!(
            render_cache_key(&audio_only, &[audio_only.clone(), anchor.clone()]),
            key
        );
        let mut overlays = vec![Overlay::new_box(0.0, 1.0), Overlay::new_text(0.2, 0.5)];
        overlays.push(Overlay::new_box(0.5, 0.5));
        assert_eq!(overlays.len(), 3);
        assert_eq!(
            render_cache_key(&smooth, &[smooth.clone(), anchor.clone()]),
            key
        );

        // Every video-affecting clip edit invalidates the cache.
        let mut trimmed = smooth.clone();
        trimmed.set_in_point(0.1);
        assert_ne!(
            render_cache_key(&trimmed, &[trimmed.clone(), anchor.clone()]),
            key
        );
        let mut faster = smooth.clone();
        faster.set_speed(0.8);
        assert_ne!(
            render_cache_key(&faster, &[faster.clone(), anchor.clone()]),
            key
        );
        let mut more_frames = smooth.clone();
        more_frames.frame_multiplier = 2;
        assert_ne!(
            render_cache_key(&more_frames, &[more_frames.clone(), anchor.clone()]),
            key
        );
        let mut unsmoothed = smooth.clone();
        unsmoothed.smooth_motion = false;
        let unsmoothed_key = render_cache_key(&unsmoothed, &[unsmoothed.clone(), anchor.clone()]);
        assert_ne!(unsmoothed_key, key);
        unsmoothed.smooth_motion = true;
        assert_eq!(
            render_cache_key(&unsmoothed, &[unsmoothed.clone(), anchor.clone()]),
            key
        );

        // A project-fps change invalidates old smooth renders.
        let mut lower_anchor = anchor.clone();
        lower_anchor.frame_multiplier = 1;
        let lower_clips = vec![smooth.clone(), lower_anchor];
        assert_eq!(project_fps(&lower_clips), 30);
        let lower_key = render_cache_key(&smooth, &lower_clips);
        assert_ne!(lower_key, key);
        assert_ne!(lower_key.file_name(), key.file_name());

        // A different preview canvas (portrait first clip) invalidates too.
        let mut portrait_first = fake_clip("portrait.mp4", 1.0);
        portrait_first.info.width = 1080;
        portrait_first.info.height = 1920;
        let portrait_clips = vec![portrait_first, smooth, fake_clip("anchor2.mp4", 2.0)];
        assert_eq!(preview_dimensions(1080, 1920), (202, 360));
        assert_ne!(render_cache_key(&portrait_clips[1], &portrait_clips), key);
        assert!(key.file_name().ends_with(".mp4"));
    }

    #[test]
    fn rendered_cache_plays_smooth_clips_and_falls_back_live() {
        let dir = temp_dir("render-cache");
        let mut smooth = make_clip(&dir, "smooth-red.mp4", "red", false);
        smooth.set_out_point(1.0);
        smooth.smooth_motion = true;
        smooth.frame_multiplier = 2;
        let mut green = make_clip(&dir, "live-green.mp4", "green", false);
        green.set_out_point(0.5);
        let clips = vec![smooth.clone(), green.clone()];
        assert_eq!(clips[0].target_fps(), 60);
        assert_eq!(project_fps(&clips), 60);
        let (width, height) = project_dimensions(&clips);
        let (preview_w, preview_h) = preview_dimensions(width, height);
        assert_eq!((preview_w, preview_h), (640, 360));

        let key = render_cache_key(&clips[0], &clips);
        let cache_path = dir.join(key.file_name());
        let cancel = AtomicBool::new(false);
        let mut last_progress = 0.0;
        render_clip_cache(
            &clips[0],
            project_fps(&clips),
            preview_w,
            preview_h,
            &cache_path,
            &cancel,
            &mut |fraction| last_progress = fraction,
        )
        .expect("clip cache renders");
        assert!(cache_path.is_file());
        assert!(last_progress > 0.9, "progress reached {last_progress}");
        let probed = crate::video::probe_video(&cache_path).expect("cache probes");
        assert!((probed.fps - 60.0).abs() < 0.5, "cache fps {}", probed.fps);
        assert!(
            (probed.duration - 1.0).abs() < 0.2,
            "cache duration {}",
            probed.duration
        );

        let mut cache = RenderCache::new();
        cache.insert(key.clone(), cache_path);
        let mut playback = spawn_video_playback_cached(&clips, 0.0, width, height, &cache)
            .expect("cached playback starts");
        assert_eq!((playback.width, playback.height), (640, 360));
        assert_eq!(playback.fps, 60);
        let frame_len = 640 * 360 * 4;
        let mut buffer = vec![0u8; frame_len];
        let index = (180 * 640 + 320) * 4;
        let mut first_green = None;
        for frame_index in 0..80 {
            playback
                .stdout
                .read_exact(&mut buffer)
                .expect("cached playback frame arrives");
            let (r, g, b) = (buffer[index], buffer[index + 1], buffer[index + 2]);
            let is_red = r > 200 && g < 40 && b < 40;
            let is_green = g > 100 && r < 80 && b < 80;
            if frame_index < 10 {
                assert!(is_red, "expected cached red frame at {frame_index}");
            }
            if frame_index >= 70 {
                assert!(is_green, "expected live green frame at {frame_index}");
            }
            if is_green && first_green.is_none() {
                first_green = Some(frame_index);
            }
        }
        let first_green = first_green.expect("cached clip switches to live clip");
        assert!(
            (50..=70).contains(&first_green),
            "unexpected clip boundary at frame {first_green}"
        );
        kill_process(&playback.child);

        // Starting mid-clip seeks into the cached file for smooth clips.
        let mut playback = spawn_video_playback_cached(&clips, 0.5, width, height, &cache)
            .expect("cached mid-clip playback starts");
        playback
            .stdout
            .read_exact(&mut buffer)
            .expect("cached seek frame arrives");
        assert!(
            buffer[index] > 200 && buffer[index + 1] < 40,
            "expected red frame after seeking into cached clip"
        );
        kill_process(&playback.child);

        // Stale/missing cache files fall back to the live graph at full preview size.
        let mut stale = RenderCache::new();
        stale.insert(key.clone(), dir.join("missing-cache.mp4"));
        let mut playback = spawn_video_playback_cached(&clips, 0.0, width, height, &stale)
            .expect("live fallback playback starts");
        assert_eq!((playback.width, playback.height), (640, 360));
        assert_eq!(playback.fps, 60);
        playback
            .stdout
            .read_exact(&mut buffer)
            .expect("live fallback frame arrives");
        assert!(
            buffer[index] > 200 && buffer[index + 1] < 40,
            "expected live red frame"
        );
        kill_process(&playback.child);

        // Cancelled renders leave no partial cache file behind.
        let cancelled = AtomicBool::new(true);
        let cancelled_path = dir.join("cancelled.mp4");
        let result = render_clip_cache(
            &clips[0],
            project_fps(&clips),
            preview_w,
            preview_h,
            &cancelled_path,
            &cancelled,
            &mut |_| {},
        );
        assert!(matches!(result, Err(ExportStop::Cancelled)));
        assert!(!cancelled_path.exists());

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn wraps_text_and_duplicates_clips_to_the_left() {
        assert_eq!(
            wrap_text("this should wrap nicely", 10),
            vec!["this", "should", "wrap", "nicely"]
        );
        assert_eq!(wrap_text("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap_text("a b\n\nc", 10), vec!["a b", "", "c"]);
        assert_eq!(
            wrap_text_to_box(
                "hello world",
                4.0 * TEXT_CHAR_WIDTH_RATIO * 10.0 + 0.1,
                10.0
            ),
            vec!["hell", "o", "worl", "d"]
        );

        let dir = temp_dir("duplicate");
        let red = make_clip(&dir, "red.mp4", "red", true);
        let green = make_clip(&dir, "green.mp4", "green", false);
        let mut clips = vec![red, green];
        assert_eq!(duplicate_clip_left(&mut clips, 1), Some(1));
        assert_eq!(clips.len(), 3);
        assert_eq!(clips[0].info.file_name(), "red.mp4");
        assert_eq!(clips[1].info.file_name(), "green.mp4");
        assert_eq!(clips[2].info.file_name(), "green.mp4");
        assert_eq!(duplicate_clip_left(&mut clips, 9), None);
        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn preview_dimensions_fit_the_canvas() {
        assert_eq!(preview_dimensions(1920, 1080), (640, 360));
        assert_eq!(preview_dimensions(1080, 1920), (202, 360));
        assert_eq!(preview_dimensions(320, 180), (640, 360));
    }

    #[test]
    fn playback_streams_frames_from_the_playhead() {
        let dir = temp_dir("playback");
        let red = make_clip(&dir, "red.mp4", "red", true);
        let green = make_clip(&dir, "green.mp4", "green", false);
        let clips = vec![red, green];
        let (width, height) = project_dimensions(&clips);

        for (start, expect_red) in [(0.5, true), (2.5, false)] {
            let mut playback =
                spawn_video_playback(&clips, start, width, height).expect("playback stream starts");
            assert_eq!((playback.width, playback.height), (640, 360));
            assert_eq!(playback.fps, 30);
            let mut frame = vec![0u8; 640 * 360 * 4];
            playback
                .stdout
                .read_exact(&mut frame)
                .expect("first playback frame arrives");
            let index = (180 * 640 + 320) * 4;
            let (r, g, b) = (frame[index], frame[index + 1], frame[index + 2]);
            if expect_red {
                assert!(r > 200 && g < 40 && b < 40, "expected red, got {r},{g},{b}");
            } else {
                assert!(g > 100 && r < 80, "expected green, got {r},{g},{b}");
            }
            kill_process(&playback.child);
        }

        let segments = playback_segments(&clips, 0.5);
        assert_eq!(segments.len(), 2);
        assert!((segments[0].1 - 0.5).abs() < 1e-9);
        let graph = build_audio_playback_graph(&clips, &segments);
        assert!(graph.contains("volume=1.0000"));
        assert!(graph.contains("anullsrc"));

        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-nostats"]);
        for (clip_index, seek, source_duration, _) in &segments {
            command
                .arg("-ss")
                .arg(format!("{seek:.4}"))
                .arg("-t")
                .arg(format!("{source_duration:.4}"))
                .arg("-i")
                .arg(&clips[*clip_index].info.path);
        }
        let pcm = command
            .arg("-filter_complex")
            .arg(&graph)
            .arg("-map")
            .arg("[aout]")
            .args(["-vn", "-f", "s16le", "-ar", "48000", "-ac", "2", "pipe:1"])
            .output()
            .expect("audio graph renders");
        assert!(
            pcm.status.success(),
            "audio graph failed: {}",
            String::from_utf8_lossy(&pcm.stderr)
        );
        // 3.5s of stereo 16-bit 48kHz audio.
        assert!(
            (600_000..=700_000).contains(&pcm.stdout.len()),
            "unexpected PCM size {}",
            pcm.stdout.len()
        );

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn previews_and_exports_edits_in_one_pass() {
        let dir = temp_dir("export");
        let red = make_clip(&dir, "red.mp4", "red", true);
        let green = make_clip(&dir, "green.mp4", "green", false);
        let clips = vec![red, green];
        let (width, height) = project_dimensions(&clips);

        let preview =
            render_preview_frame(&clips[0], 0.2, width, height).expect("preview frame renders");
        assert_eq!((preview.width, preview.height), (640, 360));
        assert_eq!(preview.rgba.len(), 640 * 360 * 4);
        let [r, g, b, _] = frame_pixel(&preview, 320, 180);
        assert!(
            r > 200 && g < 40 && b < 40,
            "expected red frame, got {r},{g},{b}"
        );

        let overlays = vec![
            Overlay::new_box(0.25, 1.5),
            Overlay {
                kind: OverlayKind::Text {
                    text: "Hello wrapping world!".to_owned(),
                    x: 0.1,
                    y: 0.1,
                    size: 0.12,
                    width: 0.3,
                    wrap: true,
                },
                start: 0.0,
                duration: 1.0,
            },
        ];
        let mut clips = clips;
        clips[0].volume = 0.5;
        clips[0].fade_in = 0.25;
        clips[1].muted = true;
        let output = dir.join("timeline.mp4");
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let outcome = export_with_progress(
            &ExportRequest {
                clips,
                overlays,
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: output.clone(),
            },
            &cancel,
            &mut |fraction| progress.push(fraction),
        )
        .expect("timeline export works");
        assert!(outcome.output.exists());
        assert!(outcome.size_bytes > 0);
        assert_eq!(outcome.duration_seconds, 4);
        assert!(!progress.is_empty());

        let probed = crate::video::probe_video(&output).expect("exported timeline probes");
        assert_eq!((probed.width, probed.height), (width, height));
        assert!(
            (probed.duration - 4.0).abs() < 0.35,
            "duration {}",
            probed.duration
        );
        assert!(probed.has_audio);

        // Frame in the box overlay window has a black center.
        let check = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-ss", "0.5", "-i"])
            .arg(&output)
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg extracts a check frame");
        assert!(check.status.success());
        let pixel = ((90 * width + 160) * 3) as usize;
        assert!(
            check.stdout[pixel] < 30
                && check.stdout[pixel + 1] < 30
                && check.stdout[pixel + 2] < 30,
            "box overlay should cover the center pixel"
        );

        let cancel = AtomicBool::new(true);
        let cancelled = export_with_progress(
            &ExportRequest {
                clips: Vec::new(),
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: dir.join("empty.mp4"),
            },
            &cancel,
            &mut |_| {},
        );
        assert!(matches!(cancelled, Err(ExportStop::Failed(_))));

        let cancelled_output = dir.join("cancelled.mp4");
        let cancelled = export_with_progress(
            &ExportRequest {
                clips: vec![make_clip(&dir, "cancel.mp4", "blue", true)],
                overlays: Vec::new(),
                width,
                height,
                format: VideoFormat::Mp4,
                quality: Quality::Balanced,
                output: cancelled_output.clone(),
            },
            &cancel,
            &mut |_| {},
        );
        assert_eq!(cancelled, Err(ExportStop::Cancelled));
        assert!(!cancelled_output.exists());

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }
}
