//! Detection of the locally installed ffmpeg toolchain.
//!
//! Lazy Media Tools deliberately shells out to the user's own `ffmpeg` and
//! `ffprobe` binaries instead of bundling codecs.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Shown when `ffmpeg` or `ffprobe` cannot be found on `PATH`.
pub const INSTALL_HINT: &str = "Lazy Media Tools needs both ffmpeg and ffprobe from your \
system installation. Install them with your package manager (for example \
`sudo pacman -S ffmpeg` on Arch, `sudo apt install ffmpeg` on Debian/Ubuntu), \
then press Re-check.";

/// A located ffmpeg-family executable and the first line of its `-version` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub path: PathBuf,
    pub version: String,
}

/// Result of looking for both tools on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegStatus {
    pub ffmpeg: Option<ToolInfo>,
    pub ffprobe: Option<ToolInfo>,
}

impl FfmpegStatus {
    /// Probe `ffmpeg` and `ffprobe` using the current process environment.
    pub fn detect() -> Self {
        match env::var_os("PATH") {
            Some(path_var) => Self::detect_in(&path_var),
            None => Self::detect_in(OsStr::new("")),
        }
    }

    /// Probe against an explicit `PATH`-style value, which keeps testing easy.
    pub fn detect_in(path_var: &OsStr) -> Self {
        Self {
            ffmpeg: probe_tool("ffmpeg", path_var),
            ffprobe: probe_tool("ffprobe", path_var),
        }
    }

    /// Both tools were found and answered `-version`.
    pub fn is_ready(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

/// Find an executable called `name` in the `PATH`-style list `path_var`.
fn find_executable_in_path(name: &str, path_var: &OsStr) -> Option<PathBuf> {
    env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Locate `name` on the given `PATH` and read the first line of `<name> -version`.
fn probe_tool(name: &str, path_var: &OsStr) -> Option<ToolInfo> {
    let path = find_executable_in_path(name, path_var)?;
    let output = Command::new(&path).arg("-version").output().ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = short_version(stdout.lines().next()?);
    if version.is_empty() {
        return None;
    }

    Some(ToolInfo { path, version })
}

/// Trim the copyright tail from an `ffmpeg -version` first line, e.g.
/// `"ffmpeg version 8.0 Copyright (c) 2000-2025 the FFmpeg developers"` becomes
/// `"ffmpeg version 8.0"`.
fn short_version(first_line: &str) -> String {
    let line = first_line.trim();
    match line.find(" Copyright") {
        Some(index) => line[..index].trim_end().to_owned(),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is set before the epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "lazymediatools-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir can be created");
        dir
    }

    fn write_script(path: &Path, body: &str, mode: u32) {
        fs::write(path, body).expect("script can be written");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode can be set");
    }

    #[test]
    fn finds_only_executable_files_on_path() {
        let dir = temp_dir("path");
        let tool = dir.join("demo-tool");
        write_script(&tool, "#!/bin/sh\nexit 0\n", 0o755);

        let plain = dir.join("not-executable");
        write_script(&plain, "data", 0o644);

        let path_var = env::join_paths([&dir]).expect("temp path is valid");
        assert_eq!(find_executable_in_path("demo-tool", &path_var), Some(tool));
        assert_eq!(find_executable_in_path("not-executable", &path_var), None);
        assert_eq!(find_executable_in_path("missing-tool", &path_var), None);
        assert_eq!(find_executable_in_path("demo-tool", OsStr::new("")), None);

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn probes_a_tool_and_reads_its_version() {
        let dir = temp_dir("probe");
        let tool = dir.join("ffmpeg");
        write_script(
            &tool,
            "#!/bin/sh\necho 'ffmpeg version 9.9-test Copyright (c) 2000-2026 the FFmpeg developers'\n",
            0o755,
        );

        let path_var = env::join_paths([&dir]).expect("temp path is valid");
        let info = probe_tool("ffmpeg", &path_var).expect("fake ffmpeg should be detected");
        assert_eq!(info.path, tool);
        assert_eq!(info.version, "ffmpeg version 9.9-test");

        fs::remove_dir_all(&dir).expect("temp dir can be removed");
    }

    #[test]
    fn short_version_trims_the_copyright_tail() {
        assert_eq!(
            short_version("ffmpeg version 8.0 Copyright (c) 2000-2025 the FFmpeg developers"),
            "ffmpeg version 8.0"
        );
        assert_eq!(short_version("ffmpeg version 8.0"), "ffmpeg version 8.0");
        assert_eq!(short_version("  "), "");
    }
}
