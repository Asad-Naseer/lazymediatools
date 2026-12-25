//! Image probing and ffmpeg-backed export: target-size compression, resizing
//! and format conversion.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Smallest target size offered for tiny images, in bytes.
const TARGET_FLOOR_BYTES: u64 = 10_000;

/// Supported image formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Bmp,
    Tiff,
}

impl ImageFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::WebP => "WebP",
            Self::Gif => "GIF",
            Self::Bmp => "BMP",
            Self::Tiff => "TIFF",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::WebP => "webp",
            Self::Gif => "gif",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
        }
    }

    pub fn from_codec(codec: &str) -> Option<Self> {
        match codec {
            "mjpeg" | "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::WebP),
            "gif" => Some(Self::Gif),
            "bmp" => Some(Self::Bmp),
            "tiff" => Some(Self::Tiff),
            _ => None,
        }
    }

    /// Formats with a quality knob that can be binary-searched toward a byte budget.
    pub const fn has_quality_knob(self) -> bool {
        matches!(self, Self::Jpeg | Self::WebP)
    }
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Metadata read from an imported image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub size_bytes: u64,
}

impl ImageInfo {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".to_owned())
    }
}

/// Pixel-dimension presets offered on export. "N% smaller" means the
/// dimensions shrink by N percent (so 85% smaller keeps 15% of the pixels
/// per axis) while the aspect ratio stays the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizePreset {
    Shrink85,
    Shrink50,
    Shrink25,
}

impl ResizePreset {
    pub const ALL: [Self; 3] = [Self::Shrink85, Self::Shrink50, Self::Shrink25];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Shrink85 => "85% smaller",
            Self::Shrink50 => "50% smaller",
            Self::Shrink25 => "25% smaller",
        }
    }

    pub const fn file_tag(self) -> &'static str {
        match self {
            Self::Shrink85 => "85-smaller",
            Self::Shrink50 => "50-smaller",
            Self::Shrink25 => "25-smaller",
        }
    }

    /// Scale applied to both dimensions.
    pub const fn scale(self) -> f64 {
        match self {
            Self::Shrink85 => 0.15,
            Self::Shrink50 => 0.5,
            Self::Shrink25 => 0.75,
        }
    }

    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        let scale = self.scale();
        let scaled_width = ((f64::from(width) * scale).round() as u32).max(1);
        let scaled_height = ((f64::from(height) * scale).round() as u32).max(1);
        (scaled_width, scaled_height)
    }
}

/// What the user picked on the export screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportChoice {
    Direct,
    Resize(ResizePreset),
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
    pub info: ImageInfo,
    pub choice: ExportChoice,
    /// `None` means the slider stayed at the original size (no compression).
    pub target_bytes: Option<u64>,
    pub format: ImageFormat,
    pub output: PathBuf,
}

/// Details of a finished export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub output: PathBuf,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    /// Extra message shown after a successful export, such as a format fallback.
    pub note: Option<String>,
}

/// The smallest output the encoder could produce at the chosen pixel size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmallestOutput {
    pub format: ImageFormat,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
}

/// Why an export failed. `smallest` is set when compression could not reach
/// the target with any format and describes the smallest achievable output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFailure {
    pub message: String,
    pub smallest: Option<SmallestOutput>,
}

impl ExportFailure {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            smallest: None,
        }
    }
}

enum AttemptError {
    CannotReach { format: ImageFormat, smallest: u64 },
    Other(String),
}

impl From<String> for AttemptError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Lowest target size offered for an image of `original` bytes: 5% of the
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

/// Read image dimensions, codec and file size using `ffprobe` and metadata.
pub fn probe_image(path: &Path) -> Result<ImageInfo, String> {
    let metadata =
        fs::metadata(path).map_err(|err| format!("Could not read `{}`: {err}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("`{}` is not a file.", path.display()));
    }

    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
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
            "`{}` is not a readable image: {reason}",
            path.display()
        ));
    }

    let (format, width, height) = parse_probe_output(&String::from_utf8_lossy(&output.stdout))?;
    Ok(ImageInfo {
        path: path.to_path_buf(),
        width,
        height,
        format,
        size_bytes: metadata.len(),
    })
}

fn parse_probe_output(text: &str) -> Result<(ImageFormat, u32, u32), String> {
    let mut codec = None;
    let mut width = None;
    let mut height = None;
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key.trim() {
            "codec_name" => codec = Some(value.trim()),
            "width" => width = value.trim().parse::<u32>().ok(),
            "height" => height = value.trim().parse::<u32>().ok(),
            _ => {}
        }
    }

    let codec = codec.ok_or_else(|| "no image stream was found".to_owned())?;
    let format = ImageFormat::from_codec(codec).ok_or_else(|| {
        format!("unsupported image format `{codec}` (supported: PNG, JPEG, WebP, GIF, BMP, TIFF)")
    })?;
    let width = width.filter(|&value| value > 0).unwrap_or(0);
    let height = height.filter(|&value| value > 0).unwrap_or(0);
    if width == 0 || height == 0 {
        return Err("the image has no readable dimensions".to_owned());
    }
    Ok((format, width, height))
}

/// Produce the export. Returns the final path's size and dimensions.
///
/// When compression cannot reach the requested target, JPEG and WebP are
/// tried in turn at the same dimensions and target, and the outcome carries a
/// note explaining the automatic fallback. If none can reach the target, the
/// failure reports the smallest achievable output.
pub fn export_image(request: &ExportRequest) -> Result<ExportOutcome, ExportFailure> {
    let target = request
        .target_bytes
        .filter(|&target| target < request.info.size_bytes);
    let (failed_format, failed_smallest) = match export_image_once(request) {
        Ok(outcome) => return Ok(outcome),
        Err(AttemptError::Other(message)) => return Err(ExportFailure::plain(message)),
        Err(AttemptError::CannotReach { format, smallest }) => (format, smallest),
    };
    let Some(target) = target else {
        return Err(ExportFailure::plain(format!(
            "{} could not reach the target size.",
            failed_format.label()
        )));
    };

    let mut attempts = vec![(failed_format, failed_smallest)];
    let mut other_error = None;
    for format in [ImageFormat::Jpeg, ImageFormat::WebP] {
        if attempts.iter().any(|(tried, _)| *tried == format) {
            continue;
        }
        let mut fallback = request.clone();
        fallback.format = format;
        fallback.output = fallback_path(&request.output, &request.info.path, format);
        match export_image_once(&fallback) {
            Ok(mut outcome) => {
                outcome.note = Some(format!(
                    "{} could not reach {} — saved as {} instead.",
                    failed_format.label(),
                    format_bytes(target),
                    format.label()
                ));
                return Ok(outcome);
            }
            Err(AttemptError::CannotReach { format, smallest }) => {
                attempts.push((format, smallest));
            }
            Err(AttemptError::Other(message)) => {
                other_error = Some(format!("{} fallback failed: {message}", format.label()));
            }
        }
    }

    let (smallest_format, smallest_bytes) = attempts
        .iter()
        .copied()
        .min_by_key(|&(_, size)| size)
        .unwrap_or((failed_format, failed_smallest));
    let (width, height) = request
        .choice
        .dimensions(request.info.width, request.info.height);
    let message = match other_error {
        Some(error) => format!("Could not reach {}: {error}", format_bytes(target)),
        None => format!(
            "Could not reach {} — the smallest possible size is {} ({}).",
            format_bytes(target),
            format_bytes(smallest_bytes),
            smallest_format.label()
        ),
    };
    Err(ExportFailure {
        message,
        smallest: Some(SmallestOutput {
            format: smallest_format,
            size_bytes: smallest_bytes,
            width,
            height,
        }),
    })
}

fn export_image_once(request: &ExportRequest) -> Result<ExportOutcome, AttemptError> {
    let info = &request.info;
    if same_file(&info.path, &request.output) {
        return Err(AttemptError::Other(
            "The output path is the same as the source image; choose another name.".to_owned(),
        ));
    }

    let target = request
        .target_bytes
        .filter(|&target| target < info.size_bytes);
    let (out_width, out_height) = request.choice.dimensions(info.width, info.height);
    let needs_scaling = out_width != info.width || out_height != info.height;
    let needs_conversion = request.format != info.format;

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
            format: info.format,
            note: None,
        });
    }

    let tmp_dir = unique_temp_dir();
    fs::create_dir_all(&tmp_dir)
        .map_err(|err| format!("Could not create a temporary folder: {err}"))?;
    let result = export_via_temp(
        request,
        out_width,
        out_height,
        needs_scaling,
        target,
        &tmp_dir,
    );
    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

fn fallback_path(requested: &Path, source: &Path, format: ImageFormat) -> PathBuf {
    let parent = requested.parent().unwrap_or_else(|| Path::new("."));
    let stem = requested
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_owned());
    let extension = format.extension();
    let mut index = 1u32;
    loop {
        let name = if index == 1 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{index}.{extension}")
        };
        let candidate = parent.join(name);
        if !candidate.exists() && !same_file(source, &candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn export_via_temp(
    request: &ExportRequest,
    width: u32,
    height: u32,
    needs_scaling: bool,
    target: Option<u64>,
    tmp_dir: &Path,
) -> Result<ExportOutcome, AttemptError> {
    let info = &request.info;
    let format = request.format;
    let mut attempt = 0u32;
    let chosen_path = match target {
        Some(target) if format == ImageFormat::Jpeg => search_quality(
            request,
            width,
            height,
            needs_scaling,
            target,
            tmp_dir,
            &mut attempt,
            2,
            31,
            false,
        )?,
        Some(target) if format == ImageFormat::WebP => search_quality(
            request,
            width,
            height,
            needs_scaling,
            target,
            tmp_dir,
            &mut attempt,
            100,
            1,
            true,
        )?,
        _ => {
            let path = tmp_dir.join(format!("attempt-{attempt}.{}", format.extension()));
            let quality = match format {
                ImageFormat::Jpeg => Some(2),
                ImageFormat::WebP => Some(90),
                _ => None,
            };
            let size = encode_frame(
                &info.path,
                &path,
                width,
                height,
                needs_scaling,
                format,
                quality,
            )?;
            if let Some(target) = target
                && size > target
            {
                let _ = fs::remove_file(&path);
                return Err(AttemptError::CannotReach {
                    format,
                    smallest: size,
                });
            }
            path
        }
    };

    copy_file(&chosen_path, &request.output)?;
    let size_bytes = fs::metadata(&request.output)
        .map_err(|err| format!("Could not read `{}`: {err}", request.output.display()))?
        .len();
    Ok(ExportOutcome {
        output: request.output.clone(),
        size_bytes,
        width,
        height,
        format,
        note: None,
    })
}

/// Binary-search an encoder quality knob for the best quality whose output
/// stays within `target`. `best_quality` is the highest-quality setting and
/// `worst_quality` the lowest; `higher_is_better` says whether a numerically
/// larger setting yields the better (and larger) image.
#[allow(clippy::too_many_arguments)]
fn search_quality(
    request: &ExportRequest,
    width: u32,
    height: u32,
    needs_scaling: bool,
    target: u64,
    tmp_dir: &Path,
    attempt: &mut u32,
    best_quality: u8,
    worst_quality: u8,
    higher_is_better: bool,
) -> Result<PathBuf, AttemptError> {
    let format = request.format;
    let info = &request.info;
    let mut encode = |quality: u8| -> Result<(PathBuf, u64), String> {
        let path = tmp_dir.join(format!("attempt-{}.{}", *attempt, format.extension()));
        *attempt += 1;
        let size = encode_frame(
            &info.path,
            &path,
            width,
            height,
            needs_scaling,
            format,
            Some(quality),
        )?;
        Ok((path, size))
    };

    let (best_path, best_size) = encode(best_quality)?;
    if best_size <= target {
        return Ok(best_path);
    }
    let _ = fs::remove_file(&best_path);

    let (worst_path, worst_size) = encode(worst_quality)?;
    if worst_size > target {
        let _ = fs::remove_file(&worst_path);
        return Err(AttemptError::CannotReach {
            format,
            smallest: worst_size,
        });
    }

    let mut best = (worst_path, worst_size, worst_quality);
    if higher_is_better {
        // Passing settings are numerically lower: worst passes, best fails.
        let (mut low, mut high) = (worst_quality, best_quality);
        while high - low > 1 {
            let candidate = low + (high - low) / 2;
            let (path, size) = encode(candidate)?;
            if size <= target {
                let _ = fs::remove_file(&best.0);
                best = (path, size, candidate);
                low = candidate;
            } else {
                let _ = fs::remove_file(&path);
                high = candidate;
            }
        }
    } else {
        // Passing settings are numerically higher (JPEG qscale): worst passes, best fails.
        let (mut low_fail, mut high_pass) = (best_quality, worst_quality);
        while high_pass - low_fail > 1 {
            let candidate = low_fail + (high_pass - low_fail) / 2;
            let (path, size) = encode(candidate)?;
            if size <= target {
                let _ = fs::remove_file(&best.0);
                best = (path, size, candidate);
                high_pass = candidate;
            } else {
                let _ = fs::remove_file(&path);
                low_fail = candidate;
            }
        }
    }

    let _ = best.2;
    Ok(best.0)
}

fn encode_frame(
    input: &Path,
    output: &Path,
    width: u32,
    height: u32,
    needs_scaling: bool,
    format: ImageFormat,
    quality: Option<u8>,
) -> Result<u64, String> {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"]);
    command.arg(input);
    if needs_scaling {
        command
            .arg("-vf")
            .arg(format!("scale={width}:{height}:flags=lanczos"));
    }
    command.args(["-frames:v", "1"]);
    match format {
        ImageFormat::Jpeg => {
            command.args(["-c:v", "mjpeg", "-pix_fmt", "yuvj420p", "-q:v"]);
            command.arg(quality.unwrap_or(2).to_string());
        }
        ImageFormat::Png => {
            command.args(["-c:v", "png"]);
        }
        ImageFormat::WebP => {
            command.args(["-c:v", "libwebp", "-compression_level", "4", "-quality"]);
            command.arg(quality.unwrap_or(90).to_string());
        }
        ImageFormat::Gif => {
            command.args(["-c:v", "gif"]);
        }
        ImageFormat::Bmp => {
            command.args(["-c:v", "bmp"]);
        }
        ImageFormat::Tiff => {
            command.args(["-c:v", "tiff"]);
        }
    }
    command.args(["-update", "1"]);
    command.arg(output);

    let result = command
        .output()
        .map_err(|err| format!("Could not run ffmpeg: {err}"))?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let reason = last_nonempty_line(&stderr).unwrap_or("ffmpeg exited with an error");
        return Err(format!("ffmpeg failed: {reason}"));
    }
    fs::metadata(output)
        .map(|meta| meta.len())
        .map_err(|err| format!("ffmpeg did not produce an output file: {err}"))
}

fn copy_file(source: &Path, destination: &Path) -> Result<(), String> {
    if let Some(parent) = destination.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(format!("The folder `{}` does not exist.", parent.display()));
    }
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
    std::env::temp_dir().join(format!("lmt-export-{}-{nanos}", std::process::id()))
}

fn last_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|line| !line.is_empty())
}

/// Suggested default filename for the save dialog.
pub fn suggested_output_name(
    info: &ImageInfo,
    choice: ExportChoice,
    format: ImageFormat,
    compressing: bool,
) -> String {
    let stem = info
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_owned());
    let suffix = match choice {
        ExportChoice::Direct if compressing || format != info.format => "compressed",
        ExportChoice::Direct => "export",
        ExportChoice::Resize(preset) if compressing => {
            return format!(
                "{stem}-{}-compressed.{}",
                preset.file_tag(),
                format.extension()
            );
        }
        ExportChoice::Resize(preset) => {
            return format!("{stem}-{}.{}", preset.file_tag(), format.extension());
        }
    };
    format!("{stem}-{suffix}.{}", format.extension())
}

/// Make sure a save-dialog path carries the chosen format's extension.
pub fn normalize_output_path(path: &Path, format: ImageFormat) -> PathBuf {
    let expected = format.extension();
    let extension_matches = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            ext == expected || (format == ImageFormat::Jpeg && ext == "jpeg")
        })
        .unwrap_or(false);
    if extension_matches {
        path.to_path_buf()
    } else {
        path.with_extension(expected)
    }
}

/// Human-readable byte size using decimal units, matching desktop file
/// managers, e.g. `512 KB`, `12.4 MB`.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = KB * 1_000.0;
    const GB: f64 = MB * 1_000.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.4} MB", value / MB)
    } else if value >= KB {
        let kilobytes = format!("{:.1}", value / KB);
        let kilobytes = kilobytes.trim_end_matches('0').trim_end_matches('.');
        format!("{kilobytes} KB")
    } else {
        format!("{bytes} B")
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
    fn resize_presets_shrink_dimensions_by_the_stated_amount() {
        assert_eq!(ResizePreset::Shrink85.dimensions(4000, 3000), (600, 450));
        assert_eq!(ResizePreset::Shrink50.dimensions(4000, 3000), (2000, 1500));
        assert_eq!(ResizePreset::Shrink25.dimensions(4000, 3000), (3000, 2250));
        assert_eq!(ResizePreset::Shrink50.dimensions(1, 1), (1, 1));
    }

    #[test]
    fn parses_ffprobe_output() {
        let parsed = parse_probe_output("codec_name=png\nwidth=1920\nheight=1080\n")
            .expect("valid probe output");
        assert_eq!(parsed, (ImageFormat::Png, 1920, 1080));
        assert!(parse_probe_output("codec_name=hevc\nwidth=10\nheight=10\n").is_err());
        assert!(parse_probe_output("codec_name=png\nwidth=0\nheight=10\n").is_err());
    }

    #[test]
    fn output_paths_get_the_selected_extension() {
        let path = Path::new("/tmp/photo");
        assert_eq!(
            normalize_output_path(path, ImageFormat::Png),
            PathBuf::from("/tmp/photo.png")
        );
        assert_eq!(
            normalize_output_path(Path::new("/tmp/photo.jpeg"), ImageFormat::Jpeg),
            PathBuf::from("/tmp/photo.jpeg")
        );
        assert_eq!(
            normalize_output_path(Path::new("/tmp/photo.png"), ImageFormat::WebP),
            PathBuf::from("/tmp/photo.webp")
        );
    }

    #[test]
    fn formats_byte_sizes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(10_000), "10 KB");
        assert_eq!(format_bytes(5_000_000), "5.0000 MB");
        assert_eq!(format_bytes(1_096_600), "1.0966 MB");
        assert_eq!(format_bytes(1_045_950), "1.0459 MB");
    }

    #[test]
    fn exports_with_target_size_resize_and_conversion() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).expect("temp dir can be created");
        let source = dir.join("source.png");
        let generated = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=1",
                "-frames:v",
                "1",
            ])
            .arg(&source)
            .status()
            .expect("ffmpeg can be started");
        assert!(generated.success(), "sample image should be generated");

        let info = probe_image(&source).expect("sample image probes");
        assert_eq!((info.width, info.height), (320, 240));
        assert_eq!(info.format, ImageFormat::Png);

        let copy_path = dir.join("copy.png");
        let copy = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: None,
            format: ImageFormat::Png,
            output: copy_path.clone(),
        })
        .expect("unchanged export copies");
        assert_eq!(copy.size_bytes, info.size_bytes);
        assert_eq!(
            fs::read(&copy_path).expect("copy readable"),
            fs::read(&source).expect("source readable")
        );

        let jpeg_path = dir.join("small.jpg");
        let target = info.size_bytes / 2;
        let jpeg = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(target),
            format: ImageFormat::Jpeg,
            output: jpeg_path,
        })
        .expect("jpeg export works");
        assert_eq!(jpeg.format, ImageFormat::Jpeg);
        assert!(jpeg.size_bytes <= target, "jpeg should meet the budget");
        assert_eq!((jpeg.width, jpeg.height), (320, 240));

        let webp_path = dir.join("resized.webp");
        let webp = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Resize(ResizePreset::Shrink50),
            target_bytes: None,
            format: ImageFormat::WebP,
            output: webp_path,
        })
        .expect("resized webp export works");
        assert_eq!(webp.format, ImageFormat::WebP);
        assert_eq!((webp.width, webp.height), (160, 120));
        let probed = probe_image(&webp.output).expect("exported image probes");
        assert_eq!((probed.width, probed.height), (160, 120));

        let resized_target = info.size_bytes / 4;
        let combined = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Resize(ResizePreset::Shrink25),
            target_bytes: Some(resized_target),
            format: ImageFormat::WebP,
            output: dir.join("resized-target.webp"),
        })
        .expect("resize plus target size works");
        assert_eq!((combined.width, combined.height), (240, 180));
        assert!(combined.size_bytes <= resized_target);

        let fallback_png_path = dir.join("fallback.png");
        let fallback = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(info.size_bytes / 2),
            format: ImageFormat::Png,
            output: fallback_png_path.clone(),
        })
        .expect("png target falls back to jpeg");
        assert_eq!(fallback.format, ImageFormat::Jpeg);
        assert_eq!(fallback.output, dir.join("fallback.jpg"));
        assert!(fallback.size_bytes <= info.size_bytes / 2);
        assert!(
            fallback
                .note
                .as_deref()
                .is_some_and(|note| note.contains("saved as JPEG instead")),
            "{:?}",
            fallback.note
        );
        assert!(fallback.output.exists());
        assert!(!fallback_png_path.exists());

        let jpeg_fallback = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(2_000),
            format: ImageFormat::Jpeg,
            output: dir.join("jpeg-fallback.jpg"),
        })
        .expect("jpeg target falls back to webp when jpeg cannot reach it");
        assert_eq!(jpeg_fallback.format, ImageFormat::WebP);
        assert_eq!(jpeg_fallback.output, dir.join("jpeg-fallback.webp"));
        assert!(jpeg_fallback.size_bytes <= 2_000);
        assert!(
            jpeg_fallback
                .note
                .as_deref()
                .is_some_and(|note| note.contains("saved as WebP instead")),
            "{:?}",
            jpeg_fallback.note
        );
        assert!(jpeg_fallback.output.exists());
        assert!(!dir.join("jpeg-fallback.jpg").exists());

        let impossible = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(1),
            format: ImageFormat::Png,
            output: dir.join("tiny.png"),
        })
        .expect_err("all fallbacks fail for an impossible target");
        assert!(
            impossible.message.contains("smallest possible size"),
            "{}",
            impossible.message
        );
        let smallest = impossible.smallest.expect("smallest output is reported");
        assert_eq!(smallest.format, ImageFormat::WebP);
        assert_eq!((smallest.width, smallest.height), (320, 240));

        let saved_at_smallest = export_image(&ExportRequest {
            info: info.clone(),
            choice: ExportChoice::Direct,
            target_bytes: Some(smallest.size_bytes),
            format: smallest.format,
            output: dir.join("smallest.webp"),
        })
        .expect("smallest reported size can be saved");
        assert_eq!(saved_at_smallest.format, smallest.format);
        assert_eq!(saved_at_smallest.size_bytes, smallest.size_bytes);
        assert!(saved_at_smallest.output.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
