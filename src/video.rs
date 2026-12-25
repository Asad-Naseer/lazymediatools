//! Video probing and ffmpeg-backed export: target-size compression, height
//! preset resizing and format conversion.

use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::image::format_bytes;

/// Smallest target size offered for tiny videos, in bytes.
const TARGET_FLOOR_BYTES: u64 = 10_000;

/// Fraction of the target budget used for video/audio bitrates; the rest
/// leaves room for container overhead and encoder variance.
const TARGET_SAFETY: f64 = 0.96;

/// Share of the bitrate budget given to audio when the source has a track.
const AUDIO_SHARE: f64 = 0.15;

/// Lowest audio bitrate used for target-size encodes, in kbps.
const MIN_AUDIO_KBPS: u32 = 16;
/// Highest audio bitrate used for target-size encodes, in kbps.
const MAX_AUDIO_KBPS: u32 = 128;

/// Low safe video bitrate floor that keeps libx264 from rejecting the encode
/// while still allowing much smaller targets than the old conservative floor.
fn min_video_kbps(width: u32, height: u32) -> u32 {
    let pixels = (width as u64) * (height as u64);
    if pixels <= 640 * 480 {
        16
    } else if pixels <= 1280 * 720 {
        24
    } else if pixels <= 1920 * 1080 {
        32
    } else if pixels <= 2560 * 1440 {
        48
    } else {
        128
    }
}

/// Supported video output formats (container + codec pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    Mp4,
    Mkv,
}

impl VideoFormat {
    pub const ALL: [Self; 2] = [Self::Mp4, Self::Mkv];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4",
            Self::Mkv => "MKV",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
        }
    }

    pub const fn muxer(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "matroska",
        }
    }

    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" => Some(Self::Mp4),
            "mkv" => Some(Self::Mkv),
            _ => None,
        }
    }
}

impl fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Metadata read from an imported video.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    /// Human-readable source container, e.g. `MP4`, `MOV`, `AVI`.
    pub format_label: String,
    /// Source container when it is one of the supported output formats.
    pub original_format: Option<VideoFormat>,
    pub has_audio: bool,
    /// Source video frame rate, used for motion interpolation targets.
    pub fps: f64,
    pub size_bytes: u64,
}

impl VideoInfo {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".to_owned())
    }
}

/// Standard output heights offered on export. Presets taller than the source
/// are hidden so the export never upscales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeightPreset {
    P2160,
    P1440,
    P1080,
    P720,
    P480,
    P360,
}

impl HeightPreset {
    pub const ALL: [Self; 6] = [
        Self::P2160,
        Self::P1440,
        Self::P1080,
        Self::P720,
        Self::P480,
        Self::P360,
    ];

    pub const fn height(self) -> u32 {
        match self {
            Self::P2160 => 2160,
            Self::P1440 => 1440,
            Self::P1080 => 1080,
            Self::P720 => 720,
            Self::P480 => 480,
            Self::P360 => 360,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::P2160 => "2160p",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
        }
    }

    /// Presets shorter than the source height, largest first.
    pub fn available(source_height: u32) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|preset| preset.height() < source_height)
            .collect()
    }

    /// Scale height to the preset and width proportionally, keeping the
    /// aspect ratio and rounding the width to an even pixel count.
    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        let scale = f64::from(self.height()) / f64::from(height.max(1));
        let scaled_width = ((f64::from(width) * scale / 2.0).round() * 2.0) as u32;
        (scaled_width.max(2), self.height())
    }
}

/// What the user picked on the export screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportChoice {
    Direct,
    Resize(HeightPreset),
}

impl ExportChoice {
    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            Self::Direct => (width, height),
            Self::Resize(preset) => preset.dimensions(width, height),
        }
    }
}

/// Everything needed to produce one export, independent of the UI.
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub info: VideoInfo,
    pub choice: ExportChoice,
    /// `None` means the slider stayed at the original size (no compression).
    pub target_bytes: Option<u64>,
    /// Lower planning budget used when the user retries after an overshoot.
    pub bitrate_budget_bytes: Option<u64>,
    pub format: VideoFormat,
    pub output: PathBuf,
}

/// Details of a finished export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub output: PathBuf,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub format: VideoFormat,
}

/// Progress reported while ffmpeg is encoding. `fraction` covers both passes
/// or the single conversion encode.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportProgress {
    pub label: String,
    pub fraction: f32,
}

/// Why a cancellable export stopped without producing an output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportStop {
    Failed(ExportFailure),
    Cancelled,
}

/// The encoded output that overshot the target and is still on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OvershootOutput {
    pub output: PathBuf,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub format: VideoFormat,
    /// False once the encode already used the lowest safe bitrates.
    pub can_retry: bool,
}

/// Why an export failed. `overshoot` is set when the chosen format could not
/// reach the target and the oversized output is waiting to be accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFailure {
    pub message: String,
    pub overshoot: Option<OvershootOutput>,
}

impl ExportFailure {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            overshoot: None,
        }
    }
}

enum AttemptError {
    CannotReach { size_bytes: u64, at_floor: bool },
    Other(String),
    Cancelled,
}

impl From<String> for AttemptError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

struct EncodeHooks<'a> {
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(ExportProgress),
    duration: f64,
}

impl EncodeHooks<'_> {
    fn emit(&mut self, label: &str, fraction: f32) {
        (self.progress)(ExportProgress {
            label: label.to_owned(),
            fraction: fraction.clamp(0.0, 1.0),
        });
    }

    fn run(
        &mut self,
        command: &mut Command,
        label: &str,
        offset: f32,
        span: f32,
    ) -> Result<(), AttemptError> {
        self.emit(label, offset);
        let cancel = self.cancel;
        let duration = self.duration;
        let progress = &mut *self.progress;
        run_ffmpeg_progress(command, duration, cancel, &mut |fraction| {
            progress(ExportProgress {
                label: label.to_owned(),
                fraction: (offset + fraction * span).clamp(0.0, 1.0),
            });
        })?;
        self.emit(label, offset + span);
        Ok(())
    }
}

/// Lowest target size offered for a video of `original` bytes: 5% of the
/// original, with a 10 KB floor, never above half the original and never
/// below 1 byte.
pub fn min_target_bytes(original: u64) -> u64 {
    if original <= 1 {
        return original;
    }
    let five_percent = (original / 20).max(1);
    five_percent
        .max(TARGET_FLOOR_BYTES)
        .min((original / 2).max(1))
        .min(original)
}

/// Read video dimensions, duration, audio presence and container using
/// `ffprobe` and file metadata.
pub fn probe_video(path: &Path) -> Result<VideoInfo, String> {
    let metadata =
        fs::metadata(path).map_err(|err| format!("Could not read `{}`: {err}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("`{}` is not a file.", path.display()));
    }

    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,width,height,avg_frame_rate,r_frame_rate:stream_tags=rotate:stream_side_data=rotation:format=format_name,duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .map_err(|err| format!("Could not run ffprobe: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = last_nonempty_line(&stderr).unwrap_or("ffprobe could not read it");
        return Err(format!(
            "`{}` is not a readable video: {reason}",
            path.display()
        ));
    }

    let probe = parse_probe_output(&String::from_utf8_lossy(&output.stdout))?;
    let (format_label, original_format) = format_label(path, &probe.format_name);
    Ok(VideoInfo {
        path: path.to_path_buf(),
        width: probe.width,
        height: probe.height,
        duration: probe.duration,
        format_label,
        original_format,
        has_audio: probe.has_audio,
        fps: probe.fps,
        size_bytes: metadata.len(),
    })
}

struct ProbeData {
    width: u32,
    height: u32,
    duration: f64,
    has_audio: bool,
    fps: f64,
    format_name: String,
}

fn parse_probe_output(text: &str) -> Result<ProbeData, String> {
    let mut has_video = false;
    let mut in_video_stream = false;
    let mut width = None;
    let mut height = None;
    let mut rotation: Option<i32> = None;
    let mut has_audio = false;
    let mut duration = None;
    let mut avg_fps = None;
    let mut r_fps = None;
    let mut format_name = String::new();

    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "codec_type" => {
                in_video_stream = value == "video";
                if in_video_stream {
                    has_video = true;
                } else if value == "audio" {
                    has_audio = true;
                }
            }
            "width" if in_video_stream && width.is_none() => {
                width = value.parse::<u32>().ok();
            }
            "height" if in_video_stream && height.is_none() => {
                height = value.parse::<u32>().ok();
            }
            "avg_frame_rate" if in_video_stream && avg_fps.is_none() => {
                avg_fps = parse_frame_rate(value);
            }
            "r_frame_rate" if in_video_stream && r_fps.is_none() => {
                r_fps = parse_frame_rate(value);
            }
            "rotation" if in_video_stream => {
                if let Ok(value) = value.parse::<i32>() {
                    rotation = Some(value);
                }
            }
            "TAG:rotate" if in_video_stream => {
                if rotation.is_none()
                    && let Ok(value) = value.parse::<i32>()
                {
                    rotation = Some(value);
                }
            }
            "format_name" => format_name = value.to_owned(),
            "duration" => duration = value.parse::<f64>().ok(),
            _ => {}
        }
    }

    if !has_video {
        return Err("no video stream was found".to_owned());
    }
    let mut width = width.filter(|&value| value > 0).unwrap_or(0);
    let mut height = height.filter(|&value| value > 0).unwrap_or(0);
    if width == 0 || height == 0 {
        return Err("the video has no readable dimensions".to_owned());
    }
    if rotation.is_some_and(|degrees| degrees.rem_euclid(180) == 90) {
        std::mem::swap(&mut width, &mut height);
    }
    let duration = duration
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| "the video has no readable duration".to_owned())?;
    Ok(ProbeData {
        width,
        height,
        duration,
        has_audio,
        fps: avg_fps.or(r_fps).unwrap_or(30.0),
        format_name,
    })
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    let text = value.trim();
    let fps = if let Some((numerator, denominator)) = text.split_once('/') {
        let numerator = numerator.trim().parse::<f64>().ok()?;
        let denominator = denominator.trim().parse::<f64>().ok()?;
        if denominator == 0.0 {
            return None;
        }
        numerator / denominator
    } else {
        text.parse::<f64>().ok()?
    };
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

fn format_label(path: &Path, format_name: &str) -> (String, Option<VideoFormat>) {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let original = extension.as_deref().and_then(VideoFormat::from_extension);
    let label = match extension.as_deref() {
        Some("mp4" | "m4v") => "MP4".to_owned(),
        Some("mkv") => "MKV".to_owned(),
        Some("webm") => "WebM".to_owned(),
        Some("mov") => "MOV".to_owned(),
        Some("avi") => "AVI".to_owned(),
        Some("wmv" | "asf") => "WMV".to_owned(),
        Some("flv") => "FLV".to_owned(),
        Some("mpg" | "mpeg") => "MPEG".to_owned(),
        Some("ts" | "m2ts" | "mts") => "MPEG-TS".to_owned(),
        Some("3gp" | "3g2") => "3GP".to_owned(),
        Some("ogv" | "ogg") => "Ogg".to_owned(),
        _ => {
            let first = format_name.split(',').next().unwrap_or("").trim();
            match first {
                "mov" => "MOV".to_owned(),
                "mp4" => "MP4".to_owned(),
                "matroska" => "MKV".to_owned(),
                "webm" => "WebM".to_owned(),
                "avi" => "AVI".to_owned(),
                "mpegts" => "MPEG-TS".to_owned(),
                "mpeg" => "MPEG".to_owned(),
                "flv" => "FLV".to_owned(),
                "asf" => "WMV".to_owned(),
                "ogg" => "Ogg".to_owned(),
                "" => "Video".to_owned(),
                other => other.to_ascii_uppercase(),
            }
        }
    };
    (label, original)
}

fn min_audio_kbps(info: &VideoInfo) -> u32 {
    if info.has_audio { MIN_AUDIO_KBPS } else { 0 }
}

/// Produce the export without progress reporting or cancellation.
#[cfg(test)]
pub fn export_video(request: &ExportRequest) -> Result<ExportOutcome, ExportFailure> {
    let cancel = AtomicBool::new(false);
    match export_video_with_progress(request, &cancel, |_| {}) {
        Ok(outcome) => Ok(outcome),
        Err(ExportStop::Failed(failure)) => Err(failure),
        Err(ExportStop::Cancelled) => Err(ExportFailure::plain("Export cancelled.")),
    }
}

/// Produce the export in the chosen format, reporting progress and honoring
/// `cancel`. If the single encode overshoots the target, its output is kept
/// and returned in the failure so the user can save it at that size.
pub fn export_video_with_progress(
    request: &ExportRequest,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(ExportProgress),
) -> Result<ExportOutcome, ExportStop> {
    let progress: &mut dyn FnMut(ExportProgress) = &mut on_progress;
    let mut hooks = EncodeHooks {
        cancel,
        progress,
        duration: request.info.duration,
    };
    let info = &request.info;
    let target = request
        .target_bytes
        .filter(|&target| target < info.size_bytes);
    match export_video_once(request, request.format.label(), &mut hooks) {
        Ok(outcome) => Ok(outcome),
        Err(AttemptError::Cancelled) => Err(ExportStop::Cancelled),
        Err(AttemptError::Other(message)) => Err(ExportStop::Failed(ExportFailure::plain(message))),
        Err(AttemptError::CannotReach {
            size_bytes,
            at_floor,
        }) => {
            let target = target.unwrap_or(info.size_bytes);
            let (width, height) = request.choice.dimensions(info.width, info.height);
            let message = if at_floor {
                format!(
                    "Could not reach {} — {} is the minimum achievable in {} at this resolution.",
                    format_bytes(target),
                    format_bytes(size_bytes),
                    request.format.label()
                )
            } else {
                format!(
                    "Could not reach {} — this encode came out at {}. Try again at a lower bitrate, or save it at this size.",
                    format_bytes(target),
                    format_bytes(size_bytes)
                )
            };
            Err(ExportStop::Failed(ExportFailure {
                message,
                overshoot: Some(OvershootOutput {
                    output: request.output.clone(),
                    size_bytes,
                    width,
                    height,
                    format: request.format,
                    can_retry: !at_floor,
                }),
            }))
        }
    }
}

fn export_video_once(
    request: &ExportRequest,
    stage: &str,
    hooks: &mut EncodeHooks<'_>,
) -> Result<ExportOutcome, AttemptError> {
    let info = &request.info;
    if same_file(&info.path, &request.output) {
        return Err(AttemptError::Other(
            "The output path is the same as the source video; choose another name.".to_owned(),
        ));
    }

    let target = request
        .target_bytes
        .filter(|&target| target < info.size_bytes);
    let (out_width, out_height) = request.choice.dimensions(info.width, info.height);
    let needs_scaling = out_width != info.width || out_height != info.height;
    let needs_conversion = Some(request.format) != info.original_format;

    if target.is_none() && !needs_scaling && !needs_conversion {
        copy_file(&info.path, &request.output)?;
        let size_bytes = fs::metadata(&request.output)
            .map_err(|err| format!("Could not read `{}`: {err}", request.output.display()))?
            .len();
        return Ok(ExportOutcome {
            output: request.output.clone(),
            size_bytes,
            width: info.width,
            height: info.height,
            format: request.format,
        });
    }

    let tmp_dir = unique_temp_dir();
    fs::create_dir_all(&tmp_dir)
        .map_err(|err| format!("Could not create a temporary folder: {err}"))?;
    let result = (|| -> Result<ExportOutcome, AttemptError> {
        let mut attempt = 0u32;
        match target {
            Some(target) => export_video_to_target(
                request,
                out_width,
                out_height,
                target,
                &tmp_dir,
                &mut attempt,
                stage,
                hooks,
            ),
            None => {
                let size_bytes = encode_quality(
                    request,
                    out_width,
                    out_height,
                    request.format,
                    &request.output,
                    stage,
                    hooks,
                )?;
                Ok(ExportOutcome {
                    output: request.output.clone(),
                    size_bytes,
                    width: out_width,
                    height: out_height,
                    format: request.format,
                })
            }
        }
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

#[allow(clippy::too_many_arguments)]
fn export_video_to_target(
    request: &ExportRequest,
    width: u32,
    height: u32,
    target: u64,
    tmp_dir: &Path,
    attempt: &mut u32,
    stage: &str,
    hooks: &mut EncodeHooks<'_>,
) -> Result<ExportOutcome, AttemptError> {
    let info = &request.info;
    let format = request.format;
    let min_video = min_video_kbps(width, height);
    let min_audio = min_audio_kbps(info);
    let budget = request
        .bitrate_budget_bytes
        .unwrap_or(target)
        .clamp(1, target);

    let total_kbps = budget as f64 * 8.0 / info.duration / 1000.0 * TARGET_SAFETY;
    let (video_kbps, audio_kbps, at_floor) = plan_rates(total_kbps, min_video, min_audio);

    let size_bytes = encode_bitrate(
        request,
        width,
        height,
        format,
        video_kbps,
        (audio_kbps > 0).then_some(audio_kbps),
        &request.output,
        tmp_dir,
        attempt,
        stage,
        hooks,
    )?;
    if size_bytes <= target {
        return Ok(ExportOutcome {
            output: request.output.clone(),
            size_bytes,
            width,
            height,
            format,
        });
    }
    // Keep the single encoded output on disk: it is what the user is asked
    // to save at the size this format reached.
    Err(AttemptError::CannotReach {
        size_bytes,
        at_floor,
    })
}

fn plan_rates(total_kbps: f64, min_video: u32, min_audio: u32) -> (u32, u32, bool) {
    let to_u32 = |value: f64| value.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    if min_audio == 0 {
        let video = to_u32(total_kbps).max(min_video);
        return (video, 0, video == min_video);
    }
    if total_kbps <= f64::from(min_video + min_audio) {
        return (min_video, min_audio, true);
    }
    let audio = to_u32(total_kbps * AUDIO_SHARE).clamp(min_audio, MAX_AUDIO_KBPS);
    let video = to_u32(total_kbps - f64::from(audio)).max(min_video);
    if video == min_video {
        return (min_video, min_audio, true);
    }
    (video, audio, false)
}

#[allow(clippy::too_many_arguments)]
fn encode_quality(
    request: &ExportRequest,
    width: u32,
    height: u32,
    format: VideoFormat,
    output: &Path,
    stage: &str,
    hooks: &mut EncodeHooks<'_>,
) -> Result<u64, AttemptError> {
    let info = &request.info;
    ensure_parent(output)?;
    let needs_scaling = width != info.width || height != info.height;
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-nostdin",
            "-y",
            "-i",
        ])
        .arg(&info.path);
    append_input_mapping(&mut command, info.has_audio, needs_scaling, width, height);
    command.args([
        "-c:v", "libx264", "-preset", "medium", "-crf", "23", "-pix_fmt", "yuv420p",
    ]);
    if info.has_audio {
        command.args(["-c:a", "aac", "-b:a", "128k"]);
    }
    if info.has_audio {
        command.arg("-shortest");
    }
    if format == VideoFormat::Mp4 {
        command.args(["-movflags", "+faststart"]);
    }
    command
        .args(["-progress", "pipe:1", "-f"])
        .arg(format.muxer())
        .arg(output);
    let label = format!("{stage} — encoding");
    if let Err(error) = hooks.run(&mut command, &label, 0.0, 1.0) {
        let _ = fs::remove_file(output);
        return Err(error);
    }
    Ok(output_size(output)?)
}

#[allow(clippy::too_many_arguments)]
fn encode_bitrate(
    request: &ExportRequest,
    width: u32,
    height: u32,
    format: VideoFormat,
    video_kbps: u32,
    audio_kbps: Option<u32>,
    output: &Path,
    tmp_dir: &Path,
    attempt: &mut u32,
    stage: &str,
    hooks: &mut EncodeHooks<'_>,
) -> Result<u64, AttemptError> {
    let info = &request.info;
    ensure_parent(output)?;
    let needs_scaling = width != info.width || height != info.height;
    let passlog = tmp_dir.join(format!("pass-{}", *attempt));
    *attempt += 1;
    let video_bitrate = format!("{video_kbps}k");

    let mut pass1 = Command::new("ffmpeg");
    pass1
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-nostdin",
            "-y",
            "-i",
        ])
        .arg(&info.path);
    append_input_mapping(&mut pass1, false, needs_scaling, width, height);
    append_video_codec(&mut pass1, Some(&video_bitrate));
    pass1
        .args(["-pass", "1", "-passlogfile"])
        .arg(&passlog)
        .args(["-an", "-progress", "pipe:1", "-f", "null", "/dev/null"]);
    let pass1_label = format!("{stage} — pass 1/2");
    hooks.run(&mut pass1, &pass1_label, 0.0, 0.5)?;

    let mut pass2 = Command::new("ffmpeg");
    pass2
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-nostdin",
            "-y",
            "-i",
        ])
        .arg(&info.path);
    append_input_mapping(
        &mut pass2,
        audio_kbps.is_some(),
        needs_scaling,
        width,
        height,
    );
    append_video_codec(&mut pass2, Some(&video_bitrate));
    pass2.args(["-pass", "2", "-passlogfile"]).arg(&passlog);
    if let Some(audio_kbps) = audio_kbps {
        pass2.args(["-c:a", "aac", "-b:a", &format!("{audio_kbps}k")]);
        pass2.arg("-shortest");
    }
    if format == VideoFormat::Mp4 {
        pass2.args(["-movflags", "+faststart"]);
    }
    pass2
        .args(["-progress", "pipe:1", "-f"])
        .arg(format.muxer())
        .arg(output);
    let pass2_label = format!("{stage} — pass 2/2");
    if let Err(error) = hooks.run(&mut pass2, &pass2_label, 0.5, 0.5) {
        let _ = fs::remove_file(output);
        return Err(error);
    }
    Ok(output_size(output)?)
}

fn append_input_mapping(
    command: &mut Command,
    include_audio: bool,
    needs_scaling: bool,
    width: u32,
    height: u32,
) {
    command.args(["-map", "0:v:0"]);
    if include_audio {
        command.args(["-map", "0:a:0?"]);
    } else {
        command.arg("-an");
    }
    command.args(["-sn", "-dn"]);
    if needs_scaling {
        command
            .arg("-vf")
            .arg(format!("scale={width}:{height}:flags=lanczos"));
    }
}

fn append_video_codec(command: &mut Command, bitrate: Option<&str>) {
    command.args(["-c:v", "libx264", "-preset", "medium"]);
    if let Some(bitrate) = bitrate {
        command.args(["-b:v", bitrate]);
    }
    command.args(["-pix_fmt", "yuv420p"]);
}

fn run_ffmpeg_progress(
    command: &mut Command,
    duration: f64,
    cancel: &AtomicBool,
    on_fraction: &mut dyn FnMut(f32),
) -> Result<(), AttemptError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AttemptError::Cancelled);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| AttemptError::Other(format!("Could not run ffmpeg: {err}")))?;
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
                    on_fraction((seconds / duration).clamp(0.0, 1.0) as f32);
                }
            } else if line.starts_with("progress=end") {
                on_fraction(1.0);
            }
        }
    }
    if cancelled || cancel.load(Ordering::Relaxed) {
        cancelled = true;
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|err| AttemptError::Other(format!("Could not wait for ffmpeg: {err}")))?;
    let stderr = stderr_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    if cancelled || cancel.load(Ordering::Relaxed) {
        return Err(AttemptError::Cancelled);
    }
    if !status.success() {
        let reason = last_nonempty_line(&stderr).unwrap_or("ffmpeg exited with an error");
        return Err(AttemptError::Other(format!("ffmpeg failed: {reason}")));
    }
    Ok(())
}

fn output_size(output: &Path) -> Result<u64, String> {
    fs::metadata(output)
        .map(|meta| meta.len())
        .map_err(|err| format!("ffmpeg did not produce an output file: {err}"))
}

fn ensure_parent(output: &Path) -> Result<(), String> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(format!("The folder `{}` does not exist.", parent.display()));
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> Result<(), String> {
    ensure_parent(destination)?;
    fs::copy(source, destination)
        .map(|_| ())
        .map_err(|err| format!("Could not write `{}`: {err}", destination.display()))
}

fn same_file(source: &Path, destination: &Path) -> bool {
    normalize_path(source) == normalize_path(destination)
}

fn normalize_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path.file_name()?;
    Some(fs::canonicalize(parent).ok()?.join(name))
}

fn unique_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("lmt-video-{}-{nanos}", std::process::id()))
}

fn last_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|line| !line.is_empty())
}

/// Suggested default filename for the save dialog.
pub fn suggested_output_name(
    info: &VideoInfo,
    choice: ExportChoice,
    format: VideoFormat,
    compressing: bool,
) -> String {
    let stem = info
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".to_owned());
    let suffix = match choice {
        ExportChoice::Direct if compressing || Some(format) != info.original_format => "compressed",
        ExportChoice::Direct => "export",
        ExportChoice::Resize(preset) if compressing => {
            return format!(
                "{stem}-{}-compressed.{}",
                preset.label(),
                format.extension()
            );
        }
        ExportChoice::Resize(preset) => {
            return format!("{stem}-{}.{}", preset.label(), format.extension());
        }
    };
    format!("{stem}-{suffix}.{}", format.extension())
}

/// Make sure a save-dialog path carries the chosen format's extension.
pub fn normalize_output_path(path: &Path, format: VideoFormat) -> PathBuf {
    let expected = format.extension();
    let extension_matches = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected));
    if extension_matches {
        path.to_path_buf()
    } else {
        path.with_extension(expected)
    }
}

/// Human-readable clip length, e.g. `0:42` or `1:02:05`.
pub fn format_duration(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.round() as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_target_scales_with_file_size() {
        assert_eq!(min_target_bytes(500_000_000), 25_000_000);
        assert_eq!(min_target_bytes(500_000), 25_000);
        assert_eq!(min_target_bytes(100_000), 10_000);
        assert_eq!(min_target_bytes(8_000), 4_000);
        assert_eq!(min_target_bytes(1), 1);
    }

    #[test]
    fn plan_rates_clamps_at_the_safe_floor() {
        assert_eq!(plan_rates(20.0, 40, 16), (40, 16, true));
        assert_eq!(plan_rates(56.0, 40, 16), (40, 16, true));
        assert_eq!(plan_rates(100.0, 40, 16), (84, 16, false));
        assert_eq!(plan_rates(10.0, 16, 0), (16, 0, true));
        assert_eq!(plan_rates(50.0, 16, 0), (50, 0, false));
    }

    #[test]
    fn height_presets_keep_aspect_ratio_and_skip_upscaling() {
        assert_eq!(HeightPreset::P720.dimensions(1920, 1080), (1280, 720));
        assert_eq!(HeightPreset::P360.dimensions(640, 480), (480, 360));
        assert_eq!(HeightPreset::P1080.dimensions(1080, 1920), (608, 1080));
        assert_eq!(
            HeightPreset::available(1080),
            vec![HeightPreset::P720, HeightPreset::P480, HeightPreset::P360]
        );
        assert_eq!(
            HeightPreset::available(720),
            vec![HeightPreset::P480, HeightPreset::P360]
        );
        assert!(HeightPreset::available(360).is_empty());
    }

    #[test]
    fn parses_ffprobe_output() {
        let parsed = parse_probe_output(
            "codec_type=video\nwidth=160\nheight=90\navg_frame_rate=30000/1001\nr_frame_rate=30/1\nrotation=90\ncodec_type=audio\nformat_name=mov,mp4,m4a,3gp,3g2,mj2\nduration=1.000000\n",
        )
        .expect("valid probe output");
        assert_eq!((parsed.width, parsed.height), (90, 160));
        assert!(parsed.has_audio);
        assert!((parsed.duration - 1.0).abs() < 1e-6);
        assert!((parsed.fps - 29.970_03).abs() < 1e-4);
        assert_eq!(parsed.format_name, "mov,mp4,m4a,3gp,3g2,mj2");

        let silent = parse_probe_output(
            "codec_type=video\nwidth=640\nheight=480\navg_frame_rate=0/0\nr_frame_rate=25/1\nformat_name=matroska,webm\nduration=12.5\n",
        )
        .expect("silent video probes");
        assert_eq!((silent.width, silent.height), (640, 480));
        assert!(!silent.has_audio);
        assert!((silent.fps - 25.0).abs() < 1e-9);

        assert!(parse_probe_output("format_name=mp4\nduration=1\n").is_err());
        assert!(
            parse_probe_output("codec_type=video\nwidth=10\nheight=10\nformat_name=mp4\n").is_err()
        );
    }

    #[test]
    fn detects_container_from_extension_and_falls_back_to_format() {
        assert_eq!(
            format_label(Path::new("/tmp/clip.mp4"), "mov,mp4"),
            ("MP4".to_owned(), Some(VideoFormat::Mp4))
        );
        assert_eq!(
            format_label(Path::new("/tmp/clip.mkv"), "matroska,webm"),
            ("MKV".to_owned(), Some(VideoFormat::Mkv))
        );
        assert_eq!(
            format_label(Path::new("/tmp/clip.webm"), "matroska,webm"),
            ("WebM".to_owned(), None)
        );
        assert_eq!(
            format_label(Path::new("/tmp/clip.mov"), "mov,mp4"),
            ("MOV".to_owned(), None)
        );
        assert_eq!(
            format_label(Path::new("/tmp/clip"), "matroska,webm"),
            ("MKV".to_owned(), None)
        );
    }

    #[test]
    fn output_paths_get_the_selected_extension() {
        assert_eq!(
            normalize_output_path(Path::new("/tmp/clip"), VideoFormat::Mp4),
            PathBuf::from("/tmp/clip.mp4")
        );
        assert_eq!(
            normalize_output_path(Path::new("/tmp/clip.MKV"), VideoFormat::Mkv),
            PathBuf::from("/tmp/clip.MKV")
        );
        assert_eq!(
            normalize_output_path(Path::new("/tmp/clip.webm"), VideoFormat::Mp4),
            PathBuf::from("/tmp/clip.mp4")
        );
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(1.0), "0:01");
        assert_eq!(format_duration(42.4), "0:42");
        assert_eq!(format_duration(3661.0), "1:01:01");
    }

    #[test]
    fn exports_with_target_size_resize_conversion_and_overshoot() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).expect("temp dir can be created");
        let source = dir.join("source.mp4");
        let generated = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x480:rate=10:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&source)
            .status()
            .expect("ffmpeg can be started");
        assert!(generated.success(), "sample video should be generated");

        let info = probe_video(&source).expect("sample video probes");
        assert_eq!((info.width, info.height), (640, 480));
        assert!((info.duration - 1.0).abs() < 0.2);
        assert_eq!(info.format_label, "MP4");
        assert_eq!(info.original_format, Some(VideoFormat::Mp4));
        assert!(info.has_audio);
        assert!((info.fps - 10.0).abs() < 0.1, "fps {}", info.fps);

        let copy_path = dir.join("copy.mp4");
        let copy = export_video(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: None,
            bitrate_budget_bytes: None,
            format: VideoFormat::Mp4,
            output: copy_path.clone(),
        })
        .expect("unchanged export copies");
        assert_eq!(copy.size_bytes, info.size_bytes);
        assert_eq!(
            fs::read(&copy_path).expect("copy readable"),
            fs::read(&source).expect("source readable")
        );

        let target = info.size_bytes / 2;
        let cancel = AtomicBool::new(false);
        let mut progress_events = Vec::new();
        let compressed = export_video_with_progress(
            &ExportRequest {
                info: info.clone(),
                choice: ExportChoice::Direct,
                target_bytes: Some(target),
                bitrate_budget_bytes: None,
                format: VideoFormat::Mp4,
                output: dir.join("compressed.mp4"),
            },
            &cancel,
            |progress| progress_events.push(progress),
        )
        .expect("mp4 target export works");
        assert_eq!(compressed.format, VideoFormat::Mp4);
        assert!(
            compressed.size_bytes <= target,
            "mp4 should meet the budget"
        );
        assert_eq!((compressed.width, compressed.height), (640, 480));
        assert!(
            progress_events
                .iter()
                .any(|event| event.label.contains("pass 1/2")),
            "{progress_events:?}"
        );
        assert!(
            progress_events
                .iter()
                .any(|event| event.label.contains("pass 2/2")),
            "{progress_events:?}"
        );
        assert!(
            progress_events.iter().any(|event| event.fraction >= 0.999),
            "{progress_events:?}"
        );
        assert!(
            !progress_events
                .iter()
                .any(|event| event.label.contains("retry")),
            "single attempt should not retry: {progress_events:?}"
        );

        let resized = export_video(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Resize(HeightPreset::P360),
            target_bytes: None,
            bitrate_budget_bytes: None,
            format: VideoFormat::Mp4,
            output: dir.join("resized.mp4"),
        })
        .expect("resized mp4 export works");
        assert_eq!(resized.format, VideoFormat::Mp4);
        assert_eq!((resized.width, resized.height), (480, 360));
        let probed = probe_video(&resized.output).expect("exported video probes");
        assert_eq!((probed.width, probed.height), (480, 360));
        assert_eq!(probed.original_format, Some(VideoFormat::Mp4));
        assert!(probed.has_audio);

        let converted = export_video(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: None,
            bitrate_budget_bytes: None,
            format: VideoFormat::Mkv,
            output: dir.join("converted.mkv"),
        })
        .expect("mkv conversion works");
        assert_eq!(converted.format, VideoFormat::Mkv);
        assert!(converted.output.exists());

        // An unreachable target stays in the chosen format, keeps its one
        // encoded output on disk, and reports the actual overshoot size.
        let tiny_target = 8 * 1024;
        let cancel = AtomicBool::new(false);
        let mut overshoot_progress = Vec::new();
        let overshoot = export_video_with_progress(
            &ExportRequest {
                info: info.clone(),
                choice: ExportChoice::Direct,
                target_bytes: Some(tiny_target),
                bitrate_budget_bytes: None,
                format: VideoFormat::Mp4,
                output: dir.join("overshoot.mp4"),
            },
            &cancel,
            |progress| overshoot_progress.push(progress),
        )
        .expect_err("tiny target overshoots in mp4");
        let ExportStop::Failed(failure) = overshoot else {
            panic!("expected a failed export");
        };
        let produced = failure.overshoot.expect("overshoot output is reported");
        assert_eq!(produced.format, VideoFormat::Mp4);
        assert_eq!(produced.output, dir.join("overshoot.mp4"));
        assert_eq!((produced.width, produced.height), (640, 480));
        assert!(produced.size_bytes > tiny_target);
        assert!(produced.output.exists());
        assert!(produced.can_retry);
        assert!(
            failure.message.contains("Try again at a lower bitrate"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("save it at this size"),
            "{}",
            failure.message
        );
        assert!(!dir.join("overshoot.mkv").exists());
        assert!(
            overshoot_progress
                .iter()
                .all(|event| event.label.starts_with("MP4")),
            "{overshoot_progress:?}"
        );
        assert!(
            !overshoot_progress
                .iter()
                .any(|event| event.label.contains("retry")),
            "single attempt should not retry: {overshoot_progress:?}"
        );

        // A retry uses a lower planning budget and can land under the target.
        let retried = export_video(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(tiny_target),
            bitrate_budget_bytes: Some(4 * 1024),
            format: VideoFormat::Mp4,
            output: dir.join("retried.mp4"),
        })
        .expect("retry with a lower budget succeeds");
        assert!(retried.size_bytes <= tiny_target);
        assert!(retried.size_bytes < produced.size_bytes);
        assert!(retried.output.exists());

        // At the encoder floor an overshoot is reported as the minimum and
        // offers no further retry.
        let floor_target = 1;
        let floor_failure = export_video(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(floor_target),
            bitrate_budget_bytes: None,
            format: VideoFormat::Mp4,
            output: dir.join("floor.mp4"),
        })
        .expect_err("floor encode overshoots a 1-byte target");
        let floor_output = floor_failure
            .overshoot
            .expect("floor output is kept for saving");
        assert!(!floor_output.can_retry);
        assert!(floor_output.size_bytes > floor_target);
        assert!(floor_output.output.exists());
        assert!(
            floor_failure.message.contains("minimum achievable in MP4"),
            "{}",
            floor_failure.message
        );

        let cancel = AtomicBool::new(true);
        let cancelled = export_video_with_progress(
            &ExportRequest {
                info: info.clone(),
                choice: ExportChoice::Direct,
                target_bytes: Some(target),
                bitrate_budget_bytes: None,
                format: VideoFormat::Mp4,
                output: dir.join("cancelled.mp4"),
            },
            &cancel,
            |_| {},
        );
        assert_eq!(cancelled, Err(ExportStop::Cancelled));
        assert!(!dir.join("cancelled.mp4").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
