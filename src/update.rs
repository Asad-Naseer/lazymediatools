//! In-app update checks and AppImage replacement from GitHub Releases.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::tools::APP_VERSION;

pub const RELEASES_PAGE: &str = "https://github.com/Asad-Naseer/lazymediatools/releases";
pub const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/Asad-Naseer/lazymediatools/releases/latest";
const UPDATE_API_ENV: &str = "LAZY_MEDIA_TOOLS_UPDATE_API";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    Offline(String),
    Failed(String),
}

impl UpdateError {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Offline(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Offline(message) | Self::Failed(message) => message,
        }
    }

    fn offline(message: impl Into<String>) -> Self {
        Self::Offline(message.into())
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub digest: Option<String>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseAsset {
    name: String,
    url: String,
    digest: Option<String>,
    size: Option<u64>,
}

/// URL used for update checks. The environment override exists for testing a
/// local release feed without publishing a real GitHub release.
fn release_api_url() -> String {
    env::var(UPDATE_API_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| LATEST_RELEASE_API.to_owned())
}

/// Ask GitHub Releases whether a newer AppImage is available.
pub fn check_for_update() -> Result<Option<ReleaseInfo>, UpdateError> {
    check_for_update_from(&release_api_url())
}

pub fn check_for_update_from(api_url: &str) -> Result<Option<ReleaseInfo>, UpdateError> {
    let json = fetch_url(api_url)?;
    let release = parse_latest_release(&json)?;
    if is_newer_version(&release.version, APP_VERSION) {
        Ok(Some(release))
    } else {
        Ok(None)
    }
}

fn fetch_url(url: &str) -> Result<String, UpdateError> {
    let user_agent = format!("LazyMediaTools/{APP_VERSION}");
    let curl = Command::new("curl")
        .arg("-fsSL")
        .arg("--connect-timeout")
        .arg("5")
        .arg("--max-time")
        .arg("20")
        .arg("-H")
        .arg(format!("User-Agent: {user_agent}"))
        .arg("-H")
        .arg("Accept: application/vnd.github+json")
        .arg(url)
        .stdin(Stdio::null())
        .output();
    match curl {
        Ok(output) if output.status.success() => String::from_utf8(output.stdout)
            .map_err(|_| UpdateError::failed("The update server returned invalid UTF-8.")),
        Ok(output) => Err(command_error(
            "Could not check for updates",
            &output,
            curl_offline(output.status.code()),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let wget = Command::new("wget")
                .arg("-qO-")
                .arg("--timeout=10")
                .arg("--tries=1")
                .arg(format!("--header=User-Agent: {user_agent}"))
                .arg("--header=Accept: application/vnd.github+json")
                .arg(url)
                .stdin(Stdio::null())
                .output()
                .map_err(|err| {
                    UpdateError::failed(format!(
                        "Could not run curl or wget to check for updates: {err}"
                    ))
                })?;
            if wget.status.success() {
                String::from_utf8(wget.stdout)
                    .map_err(|_| UpdateError::failed("The update server returned invalid UTF-8."))
            } else {
                Err(command_error(
                    "Could not check for updates",
                    &wget,
                    wget_offline(wget.status.code()),
                ))
            }
        }
        Err(err) => Err(UpdateError::failed(format!(
            "Could not run curl to check for updates: {err}"
        ))),
    }
}

fn curl_offline(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 6 | 7 | 18 | 28 | 35 | 52 | 56))
}

fn wget_offline(code: Option<i32>) -> bool {
    matches!(code, Some(4))
}

fn command_error(action: &str, output: &std::process::Output, offline: bool) -> UpdateError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    let message = if detail.is_empty() {
        format!("{action} (exit status {}).", output.status)
    } else if detail.chars().count() > 240 {
        let short: String = detail.chars().take(240).collect();
        format!("{action}: {short}...")
    } else {
        format!("{action}: {detail}")
    };
    if offline {
        UpdateError::offline(message)
    } else {
        UpdateError::failed(message)
    }
}

pub fn parse_latest_release(json: &str) -> Result<ReleaseInfo, UpdateError> {
    let tag = string_field(json, "tag_name")
        .ok_or_else(|| UpdateError::failed("The update feed did not include a release tag."))?;
    let version = tag.trim_start_matches(['v', 'V']).to_owned();
    if parse_version(&version).is_none() {
        return Err(UpdateError::failed(format!(
            "The update feed returned an unexpected tag: {tag}"
        )));
    }
    let assets = extract_assets_array(json)
        .map(extract_asset_objects)
        .unwrap_or_default()
        .into_iter()
        .filter_map(parse_asset)
        .collect::<Vec<_>>();
    let expected = format!("LazyMediaTools-{version}-x86_64.AppImage");
    let asset = assets
        .iter()
        .find(|asset| asset.name == expected)
        .or_else(|| assets.iter().find(|asset| is_appimage_asset(&asset.name)))
        .ok_or_else(|| {
            UpdateError::failed(format!(
                "Release {tag} does not include a Linux x86_64 AppImage."
            ))
        })?;
    Ok(ReleaseInfo {
        tag,
        version,
        asset_name: asset.name.clone(),
        asset_url: asset.url.clone(),
        digest: asset.digest.clone(),
        size: asset.size,
    })
}

fn parse_asset(object: &str) -> Option<ReleaseAsset> {
    let name = string_field(object, "name")?;
    let url = string_field(object, "browser_download_url")?;
    if name.is_empty() || url.is_empty() {
        return None;
    }
    Some(ReleaseAsset {
        name,
        url,
        digest: string_field(object, "digest"),
        size: u64_field(object, "size"),
    })
}

fn is_appimage_asset(name: &str) -> bool {
    name.starts_with("LazyMediaTools-") && name.ends_with("-x86_64.AppImage")
}

fn string_field(object: &str, key: &str) -> Option<String> {
    let value = field_value(object, key)?;
    parse_json_string(value)
}

fn u64_field(object: &str, key: &str) -> Option<u64> {
    let value = field_value(object, key)?;
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn field_value<'a>(object: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut search = object;
    loop {
        let index = search.find(&needle)?;
        let after_key = &search[index + needle.len()..];
        let trimmed = after_key.trim_start();
        if let Some(rest) = trimmed.strip_prefix(':') {
            return Some(rest.trim_start());
        }
        search = after_key;
    }
}

fn parse_json_string(input: &str) -> Option<String> {
    let chars: Vec<char> = input.chars().collect();
    if chars.first() != Some(&'"') {
        return None;
    }
    let mut out = String::new();
    let mut index = 1;
    while index < chars.len() {
        match chars[index] {
            '"' => return Some(out),
            '\\' => {
                index += 1;
                let escaped = *chars.get(index)?;
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::new();
                        for _ in 0..4 {
                            index += 1;
                            hex.push(*chars.get(index)?);
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            ch => out.push(ch),
        }
        index += 1;
    }
    None
}

fn extract_assets_array(json: &str) -> Option<&str> {
    let value = field_value(json, "assets")?;
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut depth = 0_i32;
    let mut in_string = false;
    let mut escaped = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&value[..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_asset_objects(array: &str) -> Vec<&str> {
    let bytes = array.as_bytes();
    let mut objects = Vec::new();
    let mut depth = 0_i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = None;
    for (index, &byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start = Some(index);
                }
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0
                    && let Some(from) = start.take()
                {
                    objects.push(&array[from..=index]);
                }
            }
            _ => {}
        }
    }
    objects
}

fn parse_version(version: &str) -> Option<[u64; 3]> {
    let core = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()?;
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let mut numbers = [0_u64; 3];
    for slot in &mut numbers {
        match parts.next() {
            Some(part) => *slot = part.parse().ok()?,
            None => break,
        }
    }
    if parts.next().is_some() {
        return None;
    }
    Some(numbers)
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

/// Download the release AppImage beside the running one, verify its checksum,
/// make it executable, and atomically replace the current AppImage.
pub fn download_and_install(release: &ReleaseInfo) -> Result<PathBuf, UpdateError> {
    let target = current_appimage_path()?;
    install_release(release, &target)?;
    Ok(target)
}

fn install_release(release: &ReleaseInfo, target: &Path) -> Result<(), UpdateError> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| UpdateError::failed("Could not determine the current AppImage filename."))?;
    let temp = parent.join(format!(".{file_name}.update-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    if let Err(error) = download_file(&release.asset_url, &temp) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Some(size) = release.size
        && fs::metadata(&temp).map(|meta| meta.len()).ok() != Some(size)
    {
        let _ = fs::remove_file(&temp);
        return Err(UpdateError::failed(
            "The downloaded update size did not match the release.",
        ));
    }
    if let Err(error) = verify_digest(&temp, release.digest.as_deref()) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&temp);
        return Err(UpdateError::failed(format!(
            "Could not make the update executable: {error}"
        )));
    }
    if let Err(error) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(UpdateError::failed(format!(
            "Could not replace the AppImage: {error}"
        )));
    }
    Ok(())
}

fn current_appimage_path() -> Result<PathBuf, UpdateError> {
    let path = env::var_os("APPIMAGE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            UpdateError::failed(format!(
                "In-app installation only works from the AppImage build. Download the new release from {RELEASES_PAGE}"
            ))
        })?;
    if !path.is_file() {
        return Err(UpdateError::failed(format!(
            "The running AppImage was not found at {}.",
            path.display()
        )));
    }
    Ok(path)
}

fn download_file(url: &str, destination: &Path) -> Result<(), UpdateError> {
    let user_agent = format!("LazyMediaTools/{APP_VERSION}");
    let curl = Command::new("curl")
        .arg("-fsSL")
        .arg("--retry")
        .arg("2")
        .arg("--connect-timeout")
        .arg("15")
        .arg("-H")
        .arg(format!("User-Agent: {user_agent}"))
        .arg("-o")
        .arg(destination)
        .arg(url)
        .stdin(Stdio::null())
        .output();
    match curl {
        Ok(output) if output.status.success() => {
            if fs::metadata(destination).is_ok_and(|meta| meta.len() > 0) {
                Ok(())
            } else {
                Err(UpdateError::failed("The downloaded update file is empty."))
            }
        }
        Ok(output) => Err(command_error(
            "Could not download the update",
            &output,
            curl_offline(output.status.code()),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let wget = Command::new("wget")
                .arg("-q")
                .arg("-O")
                .arg(destination)
                .arg("--timeout=30")
                .arg(format!("--header=User-Agent: {user_agent}"))
                .arg(url)
                .stdin(Stdio::null())
                .output()
                .map_err(|err| {
                    UpdateError::failed(format!(
                        "Could not run curl or wget to download the update: {err}"
                    ))
                })?;
            if wget.status.success() {
                if fs::metadata(destination).is_ok_and(|meta| meta.len() > 0) {
                    Ok(())
                } else {
                    Err(UpdateError::failed("The downloaded update file is empty."))
                }
            } else {
                Err(command_error(
                    "Could not download the update",
                    &wget,
                    wget_offline(wget.status.code()),
                ))
            }
        }
        Err(err) => Err(UpdateError::failed(format!(
            "Could not run curl to download the update: {err}"
        ))),
    }
}

fn verify_digest(path: &Path, digest: Option<&str>) -> Result<(), UpdateError> {
    let Some(digest) = digest else {
        return Ok(());
    };
    let expected = digest
        .trim()
        .strip_prefix("sha256:")
        .ok_or_else(|| UpdateError::failed("The release uses an unsupported update checksum."))?
        .trim()
        .to_ascii_lowercase();
    if expected.is_empty() {
        return Ok(());
    }
    let output = Command::new("sha256sum")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            UpdateError::failed(format!("Could not verify the update checksum: {err}"))
        })?;
    if !output.status.success() {
        return Err(command_error(
            "Could not verify the update checksum",
            &output,
            false,
        ));
    }
    let actual = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if actual != expected {
        return Err(UpdateError::failed(
            "The downloaded update failed its checksum check.",
        ));
    }
    Ok(())
}

/// Spawn the freshly installed AppImage and let this process exit.
pub fn launch_updated(path: &Path) -> Result<(), UpdateError> {
    Command::new(path)
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| {
            UpdateError::failed(format!(
                "Update installed, but could not restart the app: {err}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "url": "https://api.github.com/repos/Asad-Naseer/lazymediatools/releases/123",
      "tag_name": "v1.2.3",
      "name": "v1.2.3",
      "assets": [
        {
          "name": "LazyMediaTools-1.2.3-x86_64.AppImage",
          "browser_download_url": "https://github.com/Asad-Naseer/lazymediatools/releases/download/v1.2.3/LazyMediaTools-1.2.3-x86_64.AppImage",
          "digest": "sha256:abc123",
          "size": 6998520,
          "uploader": { "name": "Asad-Naseer" }
        }
      ]
    }"#;

    #[test]
    fn parses_latest_release_and_selects_appimage_asset() {
        let release = parse_latest_release(SAMPLE).expect("release parses");
        assert_eq!(release.tag, "v1.2.3");
        assert_eq!(release.version, "1.2.3");
        assert_eq!(release.asset_name, "LazyMediaTools-1.2.3-x86_64.AppImage");
        assert!(
            release
                .asset_url
                .ends_with("LazyMediaTools-1.2.3-x86_64.AppImage")
        );
        assert_eq!(release.digest.as_deref(), Some("sha256:abc123"));
        assert_eq!(release.size, Some(6_998_520));
    }

    #[test]
    fn compares_versions_by_numeric_parts() {
        assert!(is_newer_version("1.0.1", "1.0.0"));
        assert!(is_newer_version("1.1.0", "1.0.9"));
        assert!(is_newer_version("v2.0.0", "1.99.99"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.1"));
        assert!(!is_newer_version("1.0", "1.0.0"));
        assert!(!is_newer_version("not-a-version", "1.0.0"));
    }

    #[test]
    fn rejects_release_without_appimage_asset() {
        let json = r#"{"tag_name":"v1.2.3","assets":[{"name":"notes.txt","browser_download_url":"https://example.com/notes.txt"}]}"#;
        let error = parse_latest_release(json).expect_err("missing asset is an error");
        assert!(error.message().contains("AppImage"));
        assert!(!error.is_offline());
    }

    #[test]
    fn classifies_network_failures_as_offline() {
        for code in [5, 6, 7, 18, 28, 35, 52, 56] {
            assert!(curl_offline(Some(code)));
        }
        assert!(!curl_offline(Some(22)));
        assert!(wget_offline(Some(4)));
        assert!(!wget_offline(Some(8)));
        assert!(UpdateError::offline("no network").is_offline());
        assert!(!UpdateError::failed("server error").is_offline());
    }

    #[test]
    fn checks_for_update_against_feed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let body = SAMPLE.replace("1.2.3", "9.9.9");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let address = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        });
        let release = check_for_update_from(&format!("http://{address}/latest.json"))
            .expect("feed check succeeds")
            .expect("newer release found");
        server.join().expect("server joins");
        assert_eq!(release.tag, "v9.9.9");
        assert_eq!(release.asset_name, "LazyMediaTools-9.9.9-x86_64.AppImage");
    }

    #[test]
    fn downloads_verifies_and_replaces_appimage() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let payload = b"#!/bin/sh\nexit 0\n";
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let address = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(payload);
        });

        let root = std::env::temp_dir().join(format!("lmt-install-test-{}", std::process::id()));
        fs::create_dir_all(&root).expect("temp dir");
        let target = root.join("LazyMediaTools-1.0.1-x86_64.AppImage");
        fs::write(&target, b"old version").expect("old appimage");
        let root_file = root.join("payload");
        fs::write(&root_file, payload).expect("payload fixture");
        let output = Command::new("sha256sum")
            .arg(&root_file)
            .output()
            .expect("sha256sum works");
        let digest = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .expect("digest")
            .to_owned();
        let release = ReleaseInfo {
            tag: "v1.0.2".to_owned(),
            version: "1.0.2".to_owned(),
            asset_name: "LazyMediaTools-1.0.2-x86_64.AppImage".to_owned(),
            asset_url: format!("http://{address}/asset.AppImage"),
            digest: Some(format!("sha256:{digest}")),
            size: Some(payload.len() as u64),
        };
        install_release(&release, &target).expect("install succeeds");
        server.join().expect("server joins");
        assert_eq!(fs::read(&target).expect("updated file"), payload);
        let mode = fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
        let leftovers = fs::read_dir(&root)
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".update-"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn verifies_sha256_digest() {
        let root = std::env::temp_dir().join(format!("lmt-update-test-{}", std::process::id()));
        fs::create_dir_all(&root).expect("temp dir");
        let file = root.join("payload.bin");
        fs::write(&file, b"hello").expect("fixture");
        let output = Command::new("sha256sum")
            .arg(&file)
            .output()
            .expect("sha256sum works");
        let digest = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .expect("digest")
            .to_owned();
        assert!(verify_digest(&file, Some(&format!("sha256:{digest}"))).is_ok());
        assert!(verify_digest(&file, Some("sha256:deadbeef")).is_err());
        let _ = fs::remove_dir_all(root);
    }
}
