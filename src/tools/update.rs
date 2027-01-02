//! Trusted download and update of managed external tools.
//!
//! Files are downloaded from the official release metadata for `yt-dlp`
//! (GitHub) and `gallery-dl` (Codeberg), written to a temporary file, checked
//! against the release SHA-256 checksum and only then moved into place. Any
//! failure leaves the previous version untouched.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use url::Url;

use crate::core::state::{ErrorCode, TaskError};
use crate::storage::AppPaths;
use crate::tools::{ToolInfo, ToolKind, ToolState, find_in_dirs, find_program};

/// Official `yt-dlp` release endpoint.
pub const YT_DLP_RELEASE_URL: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
/// Official `gallery-dl` release endpoint.
pub const GALLERY_DL_RELEASE_URL: &str =
    "https://codeberg.org/api/v1/repos/mikf/gallery-dl/releases/latest";

const OFFICIAL_HOSTS: [&str; 5] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "codeberg.org",
];
const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
const MAX_TOOL_BYTES: u64 = 256 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 5;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Which hosts and endpoints are trusted for release metadata and assets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSources {
    pub yt_dlp_release_url: String,
    pub gallery_dl_release_url: String,
    pub allowed_hosts: Vec<String>,
    /// Only enabled for loopback test servers.
    pub allow_http: bool,
}

impl ToolSources {
    /// Official HTTPS endpoints only.
    pub fn production() -> Self {
        Self {
            yt_dlp_release_url: YT_DLP_RELEASE_URL.to_string(),
            gallery_dl_release_url: GALLERY_DL_RELEASE_URL.to_string(),
            allowed_hosts: OFFICIAL_HOSTS
                .iter()
                .map(|host| (*host).to_string())
                .collect(),
            allow_http: false,
        }
    }

    /// Sources pointing at a local HTTP test server.
    pub fn for_test(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            yt_dlp_release_url: format!("{base}/yt-dlp"),
            gallery_dl_release_url: format!("{base}/gallery-dl"),
            allowed_hosts: vec!["127.0.0.1".into(), "localhost".into()],
            allow_http: true,
        }
    }

    fn release_url(&self, tool: ToolKind) -> Option<&str> {
        match tool {
            ToolKind::YtDlp => Some(&self.yt_dlp_release_url),
            ToolKind::GalleryDl => Some(&self.gallery_dl_release_url),
            ToolKind::Ffmpeg => None,
        }
    }

    /// Whether a URL may be fetched for release metadata or tool assets.
    pub fn url_allowed(&self, url: &Url) -> bool {
        url_allowed_by(&self.allowed_hosts, self.allow_http, url)
    }
}

fn url_allowed_by(hosts: &[String], allow_http: bool, url: &Url) -> bool {
    match url.scheme() {
        "https" => {}
        "http" if allow_http => {}
        _ => return false,
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
}

/// Paths, policy and sources used to manage external tools.
#[derive(Debug, Clone)]
pub struct ToolConfig {
    pub tools_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Download missing managed tools automatically after detection.
    pub auto_install: bool,
    /// Also look for tools on `PATH`. Disabled in deterministic tests.
    pub search_path: bool,
    pub sources: ToolSources,
}

impl ToolConfig {
    /// Production configuration resolved from the application directories.
    pub fn production(paths: &AppPaths) -> Self {
        Self {
            tools_dir: paths.tools_dir(),
            cache_dir: paths.local_data_dir.join("tool-releases"),
            auto_install: true,
            search_path: true,
            sources: ToolSources::production(),
        }
    }

    /// Isolated configuration for tests: no auto install and no `PATH` lookup.
    pub fn test(tools_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            tools_dir,
            cache_dir,
            auto_install: false,
            search_path: false,
            sources: ToolSources::production(),
        }
    }

    /// Where a managed tool is installed in the local tools directory.
    pub fn target_path(&self, tool: ToolKind) -> PathBuf {
        self.tools_dir.join(tool.binary_name())
    }

    fn release_cache_path(&self, tool: ToolKind) -> PathBuf {
        self.cache_dir.join(format!("{}.json", tool.id()))
    }
}

/// A release selected for one tool, including the verified checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedRelease {
    pub tool: ToolKind,
    pub tag: String,
    pub version: String,
    pub asset_name: String,
    pub asset_url: String,
    /// Lowercase hexadecimal SHA-256 digest of the asset.
    pub sha256: String,
}

/// Progress reported while a tool is downloaded and verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDownloadProgress {
    Downloading {
        done_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
}

#[derive(Deserialize)]
struct ReleaseResponse {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

struct ParsedRelease {
    tag: String,
    version: String,
    asset_name: String,
    asset_url: Url,
    checksum_url: Option<Url>,
    checksum_asset_name: String,
    digest: Option<String>,
}

/// Official asset name for the running platform, or `None` if unsupported.
pub fn asset_name(tool: ToolKind) -> Option<&'static str> {
    asset_name_for(tool, std::env::consts::OS, std::env::consts::ARCH)
}

fn asset_name_for(tool: ToolKind, os: &str, arch: &str) -> Option<&'static str> {
    match tool {
        ToolKind::YtDlp => Some(match (os, arch) {
            ("windows", "x86_64") => "yt-dlp.exe",
            ("windows", "aarch64") => "yt-dlp_arm64.exe",
            ("windows", "x86") => "yt-dlp_x86.exe",
            ("linux", "x86_64") => "yt-dlp_linux",
            ("linux", "aarch64") => "yt-dlp_linux_aarch64",
            ("linux", "arm") => "yt-dlp_linux_armv7l",
            ("macos", "x86_64" | "aarch64") => "yt-dlp_macos",
            _ => return None,
        }),
        ToolKind::GalleryDl => Some(match (os, arch) {
            ("windows", "x86") => "gallery-dl_x86.exe",
            ("windows", _) => "gallery-dl.exe",
            ("linux" | "macos", "x86_64" | "aarch64" | "arm") => "gallery-dl.bin",
            _ => return None,
        }),
        ToolKind::Ffmpeg => None,
    }
}

fn checksum_asset_name(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::YtDlp => "SHA2-256SUMS",
        ToolKind::GalleryDl => "SHA256SUMS",
        ToolKind::Ffmpeg => "SHA256SUMS",
    }
}

/// Removes a leading `v` from release tags such as `v1.2.3`.
pub fn normalize_version(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_string()
}

/// Whether `remote` is newer than `local`, comparing numeric components.
pub fn remote_is_newer(remote: &str, local: &str) -> bool {
    let remote = normalize_version(remote);
    let local = normalize_version(local);
    let remote_parts = version_parts(&remote);
    let local_parts = version_parts(&local);
    if remote_parts.is_empty() && local_parts.is_empty() {
        return remote != local;
    }
    for index in 0..remote_parts.len().max(local_parts.len()) {
        let a = remote_parts.get(index).copied().unwrap_or(0);
        let b = local_parts.get(index).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn version_parts(version: &str) -> Vec<u64> {
    version
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

/// Detects one tool and reads its version when it is a managed tool.
pub async fn detect_tool(config: &ToolConfig, kind: ToolKind) -> ToolInfo {
    let path = if config.search_path {
        find_program(kind.binary_name(), std::slice::from_ref(&config.tools_dir))
    } else {
        find_in_dirs(kind.binary_name(), std::slice::from_ref(&config.tools_dir))
    };
    match path {
        Some(path) => {
            let version = if kind.is_managed() {
                detect_version(&path).await
            } else {
                None
            };
            ToolInfo {
                kind,
                path: Some(path),
                version,
                state: ToolState::Ready,
            }
        }
        None => ToolInfo {
            kind,
            path: None,
            version: None,
            state: ToolState::Missing,
        },
    }
}

/// Runs `<program> --version` and returns the first token of its first line.
pub async fn detect_version(program: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: do not flash a console window for the child.
        command.creation_flags(0x0800_0000);
    }
    let child = command.spawn().ok()?;
    let output = tokio::time::timeout(VERSION_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let version = line.split_whitespace().next()?;
    if version.is_empty() || version.len() > 64 {
        return None;
    }
    Some(normalize_version(version))
}

/// Fetches fresh release metadata from the official source and updates the
/// local cache on success.
pub async fn fetch_latest_release(
    config: &ToolConfig,
    tool: ToolKind,
    cancel: &CancellationToken,
) -> Result<CachedRelease, TaskError> {
    let release_url = config
        .sources
        .release_url(tool)
        .ok_or_else(|| TaskError::new(ErrorCode::ToolUpdate, "tool is not managed"))?;
    let release_url = parse_allowed_url(&config.sources, release_url, "release endpoint")?;
    let client = build_client(&config.sources)?;
    let bytes = get_bytes(
        &client,
        release_url,
        MAX_RELEASE_JSON_BYTES,
        cancel,
        "release metadata",
    )
    .await?;
    let parsed = parse_release(tool, &bytes, &config.sources)?;
    let sha256 = resolve_checksum(&client, &config.sources, &parsed, cancel).await?;
    let release = CachedRelease {
        tool,
        tag: parsed.tag,
        version: parsed.version,
        asset_name: parsed.asset_name,
        asset_url: parsed.asset_url.to_string(),
        sha256,
    };
    if let Err(err) = save_cached_release(config, &release) {
        warn!(tool = tool.id(), "could not cache release metadata: {err}");
    }
    Ok(release)
}

/// Loads release metadata cached by an earlier successful fetch, if valid.
pub fn load_cached_release(config: &ToolConfig, tool: ToolKind) -> Option<CachedRelease> {
    let path = config.release_cache_path(tool);
    let text = std::fs::read_to_string(path).ok()?;
    let release: CachedRelease = serde_json::from_str(&text).ok()?;
    if release.tool != tool {
        return None;
    }
    validate_cached_release(config, tool, &release).ok()?;
    Some(release)
}

fn save_cached_release(config: &ToolConfig, release: &CachedRelease) -> std::io::Result<()> {
    std::fs::create_dir_all(&config.cache_dir)?;
    let path = config.release_cache_path(release.tool);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(release)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    std::fs::write(&tmp, text)?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path)?;
    }
    Ok(())
}

fn validate_cached_release(
    config: &ToolConfig,
    tool: ToolKind,
    release: &CachedRelease,
) -> Result<(), TaskError> {
    if release.tool != tool || release.tag.trim().is_empty() || release.version.trim().is_empty() {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "cached release metadata is invalid",
        ));
    }
    let expected_asset = asset_name(tool)
        .ok_or_else(|| TaskError::new(ErrorCode::ToolUpdate, "unsupported platform"))?;
    if release.asset_name != expected_asset {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "cached release asset does not match this platform",
        ));
    }
    validate_sha256_hex(&release.sha256).map_err(|err| {
        TaskError::new(
            ErrorCode::ToolUpdate,
            format!("cached release checksum is invalid: {err}"),
        )
    })?;
    let url = parse_allowed_url(&config.sources, &release.asset_url, "cached asset")?;
    if !asset_url_matches(&url, &release.asset_name) {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "cached asset URL does not match the asset name",
        ));
    }
    Ok(())
}

fn build_client(sources: &ToolSources) -> Result<reqwest::Client, TaskError> {
    let hosts = sources.allowed_hosts.clone();
    let allow_http = sources.allow_http;
    let policy = Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if url_allowed_by(&hosts, allow_http, attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirect to an untrusted host")
        }
    });
    reqwest::Client::builder()
        .user_agent(format!("Jalb/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .redirect(policy)
        .build()
        .map_err(|err| TaskError::new(ErrorCode::ToolUpdate, format!("build HTTP client: {err}")))
}

fn parse_allowed_url(sources: &ToolSources, raw: &str, label: &str) -> Result<Url, TaskError> {
    let url = Url::parse(raw.trim()).map_err(|err| {
        TaskError::new(ErrorCode::ToolUpdate, format!("invalid {label} URL: {err}"))
    })?;
    if !sources.url_allowed(&url) {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            format!("{label} URL is not from an official host"),
        ));
    }
    Ok(url)
}

fn asset_url_matches(url: &Url, asset_name: &str) -> bool {
    url.path().rsplit('/').next() == Some(asset_name)
}

fn parse_release(
    tool: ToolKind,
    bytes: &[u8],
    sources: &ToolSources,
) -> Result<ParsedRelease, TaskError> {
    let response: ReleaseResponse = serde_json::from_slice(bytes).map_err(|err| {
        TaskError::new(
            ErrorCode::ToolUpdate,
            format!("parse release metadata: {err}"),
        )
    })?;
    let tag = response.tag_name.trim().to_string();
    if tag.is_empty()
        || tag.len() > 80
        || tag.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "release metadata has an invalid tag",
        ));
    }
    let version = normalize_version(&tag);
    if version.is_empty() {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "release metadata has an empty version",
        ));
    }
    let asset_name = asset_name(tool)
        .ok_or_else(|| TaskError::new(ErrorCode::ToolUpdate, "unsupported platform"))?;
    let sums_name = checksum_asset_name(tool);

    let mut selected: Option<(Url, Option<String>)> = None;
    let mut checksum_url: Option<Url> = None;
    for asset in response.assets {
        if asset.name == asset_name {
            let url = parse_allowed_url(sources, &asset.browser_download_url, "release asset")?;
            if !asset_url_matches(&url, asset_name) {
                return Err(TaskError::new(
                    ErrorCode::ToolUpdate,
                    "release asset URL does not match the asset name",
                ));
            }
            let digest = match asset.digest {
                Some(digest) if !digest.trim().is_empty() => {
                    let digest = digest.trim();
                    let Some(hex) = digest.strip_prefix("sha256:") else {
                        return Err(TaskError::new(
                            ErrorCode::ToolUpdate,
                            "release asset digest is not SHA-256",
                        ));
                    };
                    let hex = validate_sha256_hex(hex).map_err(|err| {
                        TaskError::new(
                            ErrorCode::ToolUpdate,
                            format!("release asset digest is invalid: {err}"),
                        )
                    })?;
                    Some(hex)
                }
                _ => None,
            };
            selected = Some((url, digest));
        } else if asset.name == sums_name {
            let url = parse_allowed_url(sources, &asset.browser_download_url, "checksum file")?;
            if !asset_url_matches(&url, sums_name) {
                return Err(TaskError::new(
                    ErrorCode::ToolUpdate,
                    "checksum URL does not match its asset name",
                ));
            }
            checksum_url = Some(url);
        }
    }

    let (asset_url, digest) = selected.ok_or_else(|| {
        TaskError::new(
            ErrorCode::ToolUpdate,
            format!("release metadata has no asset named {asset_name}"),
        )
    })?;
    if digest.is_none() && checksum_url.is_none() {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "release metadata has no SHA-256 checksum",
        ));
    }
    Ok(ParsedRelease {
        tag,
        version,
        asset_name: asset_name.to_string(),
        asset_url,
        checksum_url,
        checksum_asset_name: sums_name.to_string(),
        digest,
    })
}

async fn resolve_checksum(
    client: &reqwest::Client,
    sources: &ToolSources,
    release: &ParsedRelease,
    cancel: &CancellationToken,
) -> Result<String, TaskError> {
    if let Some(digest) = &release.digest {
        return Ok(digest.clone());
    }
    let checksum_url = release
        .checksum_url
        .clone()
        .ok_or_else(|| TaskError::new(ErrorCode::ToolUpdate, "release has no SHA-256 checksum"))?;
    if !sources.url_allowed(&checksum_url)
        || !asset_url_matches(&checksum_url, &release.checksum_asset_name)
    {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "checksum URL is not from an official host",
        ));
    }
    let bytes = get_bytes(
        client,
        checksum_url,
        MAX_CHECKSUM_BYTES,
        cancel,
        "checksum file",
    )
    .await?;
    let text = String::from_utf8_lossy(&bytes);
    parse_checksum_file(&text, &release.asset_name).ok_or_else(|| {
        TaskError::new(
            ErrorCode::ToolUpdate,
            format!(
                "checksum file has no SHA-256 entry for {}",
                release.asset_name
            ),
        )
    })
}

/// Finds the SHA-256 line for `asset_name` in a GNU-style checksum file.
pub fn parse_checksum_file(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*');
        if name == asset_name {
            return validate_sha256_hex(hash).ok();
        }
    }
    None
}

fn validate_sha256_hex(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected 64 hexadecimal characters");
    }
    Ok(value.to_ascii_lowercase())
}

async fn get_bytes(
    client: &reqwest::Client,
    url: Url,
    max_bytes: usize,
    cancel: &CancellationToken,
    label: &str,
) -> Result<Vec<u8>, TaskError> {
    let send = client.get(url).timeout(REQUEST_TIMEOUT).send();
    tokio::pin!(send);
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled_error()),
        result = &mut send => result.map_err(|err| {
            TaskError::new(ErrorCode::ToolUpdate, format!("{label} request failed: {err}"))
        })?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            format!("{label} request status {}", status.as_u16()),
        ));
    }
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            format!("{label} response is too large"),
        ));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_error()),
            chunk = stream.next() => chunk,
        };
        match chunk {
            Some(Ok(chunk)) => {
                if bytes.len() + chunk.len() > max_bytes {
                    return Err(TaskError::new(
                        ErrorCode::ToolUpdate,
                        format!("{label} response is too large"),
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(err)) => {
                return Err(TaskError::new(
                    ErrorCode::ToolUpdate,
                    format!("{label} download failed: {err}"),
                ));
            }
            None => break,
        }
    }
    Ok(bytes)
}

/// Downloads the release asset to a temporary file, verifies its SHA-256
/// digest and atomically replaces the installed tool only after verification.
pub async fn download_and_install(
    config: &ToolConfig,
    tool: ToolKind,
    release: &CachedRelease,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(ToolDownloadProgress),
) -> Result<PathBuf, TaskError> {
    validate_cached_release(config, tool, release)?;
    let url = parse_allowed_url(&config.sources, &release.asset_url, "release asset")?;
    let target = config.target_path(tool);
    tokio::fs::create_dir_all(&config.tools_dir)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("create tools folder: {err}")))?;
    let temp_path = temp_download_path(&config.tools_dir, tool);
    let client = build_client(&config.sources)?;

    let result = download_and_install_inner(
        &client,
        &url,
        &release.sha256,
        &target,
        &temp_path,
        cancel,
        &mut on_progress,
    )
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp_path).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn download_and_install_inner(
    client: &reqwest::Client,
    url: &Url,
    expected_sha256: &str,
    target: &Path,
    temp_path: &Path,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(ToolDownloadProgress),
) -> Result<PathBuf, TaskError> {
    let send = client.get(url.clone()).send();
    tokio::pin!(send);
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled_error()),
        result = &mut send => result.map_err(|err| {
            TaskError::new(ErrorCode::ToolUpdate, format!("tool download failed: {err}"))
        })?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            format!("tool download status {}", status.as_u16()),
        ));
    }
    let total = response.content_length();
    if let Some(total) = total
        && total > MAX_TOOL_BYTES
    {
        return Err(TaskError::new(
            ErrorCode::ToolUpdate,
            "tool download is too large",
        ));
    }
    let mut file = tokio::fs::File::create(temp_path)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("create tool temp file: {err}")))?;
    let mut stream = response.bytes_stream();
    let mut done = 0u64;
    let mut last_emit: Option<Instant> = None;
    on_progress(ToolDownloadProgress::Downloading {
        done_bytes: 0,
        total_bytes: total,
    });
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_error()),
            chunk = stream.next() => chunk,
        };
        match next {
            Some(Ok(chunk)) => {
                done = done.saturating_add(chunk.len() as u64);
                if done > MAX_TOOL_BYTES {
                    return Err(TaskError::new(
                        ErrorCode::ToolUpdate,
                        "tool download is too large",
                    ));
                }
                file.write_all(&chunk).await.map_err(|err| {
                    TaskError::new(ErrorCode::Io, format!("write tool temp file: {err}"))
                })?;
                let due = last_emit
                    .map(|last| last.elapsed() >= PROGRESS_INTERVAL)
                    .unwrap_or(true);
                if due {
                    last_emit = Some(Instant::now());
                    on_progress(ToolDownloadProgress::Downloading {
                        done_bytes: done,
                        total_bytes: total,
                    });
                }
            }
            Some(Err(err)) => {
                return Err(TaskError::new(
                    ErrorCode::ToolUpdate,
                    format!("tool download failed: {err}"),
                ));
            }
            None => break,
        }
    }
    if let Err(err) = file.flush().await {
        return Err(TaskError::new(
            ErrorCode::Io,
            format!("write tool temp file: {err}"),
        ));
    }
    drop(file);
    if cancel.is_cancelled() {
        return Err(cancelled_error());
    }
    on_progress(ToolDownloadProgress::Downloading {
        done_bytes: done,
        total_bytes: total.or(Some(done)),
    });
    on_progress(ToolDownloadProgress::Verifying);
    let actual = sha256_file(temp_path, cancel).await?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(TaskError::new(
            ErrorCode::ToolChecksum,
            format!("sha-256 mismatch: expected {expected_sha256}, got {actual}"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(temp_path, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("set tool permissions: {err}")))?;
    }
    replace_binary(temp_path, target).await?;
    Ok(target.to_path_buf())
}

fn temp_download_path(tools_dir: &Path, tool: ToolKind) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    tools_dir.join(format!(
        ".{}.download-{}-{counter}",
        tool.binary_name(),
        std::process::id()
    ))
}

#[cfg(windows)]
fn backup_path(target: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tool".into());
    target.with_file_name(format!(".{name}.old-{}-{counter}", std::process::id()))
}

async fn replace_binary(temp: &Path, target: &Path) -> Result<(), TaskError> {
    #[cfg(not(windows))]
    {
        tokio::fs::rename(temp, target)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("replace tool binary: {err}")))
    }
    #[cfg(windows)]
    {
        let exists = matches!(tokio::fs::try_exists(target).await, Ok(true));
        if !exists {
            return tokio::fs::rename(temp, target).await.map_err(|err| {
                TaskError::new(ErrorCode::Io, format!("install tool binary: {err}"))
            });
        }
        let backup = backup_path(target);
        tokio::fs::rename(target, &backup).await.map_err(|err| {
            TaskError::new(
                ErrorCode::Io,
                format!("move old tool aside (is it running?): {err}"),
            )
        })?;
        match tokio::fs::rename(temp, target).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(&backup).await;
                Ok(())
            }
            Err(err) => {
                let _ = tokio::fs::rename(&backup, target).await;
                Err(TaskError::new(
                    ErrorCode::Io,
                    format!("replace tool binary: {err}"),
                ))
            }
        }
    }
}

async fn sha256_file(path: &Path, cancel: &CancellationToken) -> Result<String, TaskError> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|err| TaskError::new(ErrorCode::Io, format!("open tool temp file: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled_error());
        }
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|err| TaskError::new(ErrorCode::Io, format!("read tool temp file: {err}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    Ok(hex_encode(&digest))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(
            out,
            "{}{}",
            HEX[(byte >> 4) as usize] as char,
            HEX[(byte & 0x0f) as usize] as char
        );
    }
    out
}

fn cancelled_error() -> TaskError {
    TaskError::code(ErrorCode::Cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "jalb-tools-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    struct TestServer {
        base: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_server<F>(handler: F) -> TestServer
    where
        F: Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let handler = handler.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let path = read_request_path(&mut stream);
                            handler(&path, &mut stream);
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        TestServer {
            base: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }

    fn read_request_path(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let line = text.lines().next().unwrap_or("");
        line.split_whitespace().nth(1).unwrap_or("/").to_string()
    }

    fn respond(stream: &mut TcpStream, content_type: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    }

    fn test_config(base: &str) -> ToolConfig {
        let dir = temp_dir("config");
        ToolConfig {
            tools_dir: dir.join("tools"),
            cache_dir: dir.join("cache"),
            auto_install: false,
            search_path: false,
            sources: ToolSources::for_test(base),
        }
    }

    fn sha256_hex(payload: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(payload);
        hex_encode(&hasher.finalize())
    }

    fn release_json(tag: &str, asset_name: &str, url: &str, digest: Option<&str>) -> Vec<u8> {
        let asset = match digest {
            Some(digest) => serde_json::json!({
                "name": asset_name,
                "browser_download_url": url,
                "digest": digest,
            }),
            None => serde_json::json!({
                "name": asset_name,
                "browser_download_url": url,
            }),
        };
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag,
            "assets": [asset],
        }))
        .expect("json")
    }

    #[test]
    fn version_normalization_and_comparison() {
        assert_eq!(normalize_version("v1.32.23"), "1.32.23");
        assert_eq!(normalize_version(" V2024.01.02 "), "2024.01.02");
        assert!(remote_is_newer("v2.0", "1.9.9"));
        assert!(remote_is_newer("1.2.10", "1.2.9"));
        assert!(remote_is_newer("1.2.1", "1.2"));
        assert!(!remote_is_newer("1.2.0", "1.2"));
        assert!(!remote_is_newer("v1.2.3", "1.2.3"));
        assert!(!remote_is_newer("1.2.3", "1.2.4"));
    }

    #[test]
    fn checksum_file_parsing() {
        let hash = "a".repeat(64);
        let text = format!("# comment\n{hash}  yt-dlp.exe\n{hash} *yt-dlp_linux\n");
        assert_eq!(parse_checksum_file(&text, "yt-dlp.exe"), Some(hash.clone()));
        assert_eq!(
            parse_checksum_file(&text, "yt-dlp_linux"),
            Some(hash.clone())
        );
        assert_eq!(parse_checksum_file(&text, "missing"), None);
        let bad = format!("{}  yt-dlp.exe\n", "z".repeat(64));
        assert_eq!(parse_checksum_file(&bad, "yt-dlp.exe"), None);
    }

    #[test]
    fn selects_official_assets_for_platforms() {
        assert_eq!(
            asset_name_for(ToolKind::YtDlp, "windows", "x86_64"),
            Some("yt-dlp.exe")
        );
        assert_eq!(
            asset_name_for(ToolKind::YtDlp, "windows", "aarch64"),
            Some("yt-dlp_arm64.exe")
        );
        assert_eq!(
            asset_name_for(ToolKind::YtDlp, "linux", "arm"),
            Some("yt-dlp_linux_armv7l")
        );
        assert_eq!(asset_name_for(ToolKind::YtDlp, "plan9", "x86_64"), None);
        assert_eq!(
            asset_name_for(ToolKind::GalleryDl, "windows", "x86"),
            Some("gallery-dl_x86.exe")
        );
        assert_eq!(
            asset_name_for(ToolKind::GalleryDl, "windows", "x86_64"),
            Some("gallery-dl.exe")
        );
        assert_eq!(
            asset_name_for(ToolKind::GalleryDl, "macos", "aarch64"),
            Some("gallery-dl.bin")
        );
        assert_eq!(
            asset_name_for(ToolKind::GalleryDl, "linux", "x86_64"),
            Some("gallery-dl.bin")
        );
        assert_eq!(asset_name(ToolKind::Ffmpeg), None);
    }

    #[test]
    fn url_allowlist_only_accepts_official_https_hosts() {
        let sources = ToolSources::production();
        let good = Url::parse(YT_DLP_RELEASE_URL).expect("url");
        assert!(sources.url_allowed(&good));
        let asset = Url::parse("https://github.com/yt-dlp/yt-dlp/releases/download/1/yt-dlp.exe")
            .expect("url");
        assert!(sources.url_allowed(&asset));
        let http = Url::parse("http://github.com/yt-dlp/yt-dlp/releases/latest").expect("url");
        assert!(!sources.url_allowed(&http));
        let evil = Url::parse("https://example.com/yt-dlp.exe").expect("url");
        assert!(!sources.url_allowed(&evil));
        let test_sources = ToolSources::for_test("http://127.0.0.1:1234");
        assert!(test_sources.url_allowed(&Url::parse("http://127.0.0.1:1234/x").expect("url")));
        assert!(!test_sources.url_allowed(&Url::parse("http://example.com/x").expect("url")));
    }

    #[tokio::test]
    async fn fetch_release_uses_checksum_file_and_caches_metadata() {
        let asset = asset_name(ToolKind::GalleryDl).expect("asset");
        let payload = b"gallery-dl-binary-v2".to_vec();
        let hash = sha256_hex(&payload);
        let payload_for_server = payload.clone();
        let asset_for_server = asset.to_string();
        let hash_for_server = hash.clone();
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let base_for_server = base_holder.clone();
        let server = spawn_server(move |path, stream| {
            let base = base_for_server.lock().unwrap().clone();
            match path {
                "/gallery-dl" => {
                    let asset_url = format!("{}/{}", base, asset_for_server);
                    let sums_url = format!("{}/SHA256SUMS", base);
                    let body = serde_json::to_vec(&serde_json::json!({
                        "tag_name": "v1.2.3",
                        "assets": [
                            {
                                "name": asset_for_server,
                                "browser_download_url": asset_url,
                            },
                            {
                                "name": "SHA256SUMS",
                                "browser_download_url": sums_url,
                            },
                        ],
                    }))
                    .expect("json");
                    respond(stream, "application/json", &body);
                }
                "/SHA256SUMS" => {
                    let body = format!("{hash_for_server}  {asset_for_server}\n");
                    respond(stream, "text/plain", body.as_bytes());
                }
                path if path == format!("/{asset_for_server}") => {
                    respond(stream, "application/octet-stream", &payload_for_server);
                }
                _ => respond(stream, "text/plain", b"not found"),
            }
        });
        *base_holder.lock().unwrap() = server.base.clone();
        let config = test_config(&server.base);
        let cancel = CancellationToken::new();
        let release = fetch_latest_release(&config, ToolKind::GalleryDl, &cancel)
            .await
            .expect("release");
        assert_eq!(release.version, "1.2.3");
        assert_eq!(release.tag, "v1.2.3");
        assert_eq!(release.asset_name, asset);
        assert_eq!(release.sha256, hash);
        assert_eq!(
            load_cached_release(&config, ToolKind::GalleryDl),
            Some(release.clone())
        );
        let cache_file = config.release_cache_path(ToolKind::GalleryDl);
        let cached_text = std::fs::read_to_string(cache_file).expect("cache file");
        assert!(cached_text.contains("gallery-dl"));

        std::fs::create_dir_all(&config.tools_dir).expect("tools dir");
        let target = config.target_path(ToolKind::GalleryDl);
        std::fs::write(&target, b"old-version").expect("write old");
        let mut saw_verifying = false;
        let installed = download_and_install(
            &config,
            ToolKind::GalleryDl,
            &release,
            &cancel,
            |progress| {
                if progress == ToolDownloadProgress::Verifying {
                    saw_verifying = true;
                }
            },
        )
        .await
        .expect("install");
        assert_eq!(installed, target);
        assert!(saw_verifying);
        assert_eq!(std::fs::read(&target).expect("read installed"), payload);
        let leftovers: Vec<_> = std::fs::read_dir(&config.tools_dir)
            .expect("read tools dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ToolKind::GalleryDl.binary_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn cached_release_with_untrusted_url_is_rejected() {
        let config = test_config("http://127.0.0.1:1");
        let asset = asset_name(ToolKind::YtDlp).expect("asset");
        std::fs::create_dir_all(&config.cache_dir).expect("cache dir");
        let release = CachedRelease {
            tool: ToolKind::YtDlp,
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            asset_name: asset.into(),
            asset_url: format!("https://evil.example/{asset}"),
            sha256: "a".repeat(64),
        };
        let path = config.release_cache_path(ToolKind::YtDlp);
        std::fs::write(&path, serde_json::to_string(&release).expect("json")).expect("write");
        assert_eq!(load_cached_release(&config, ToolKind::YtDlp), None);
    }

    #[tokio::test]
    async fn fetch_release_rejects_untrusted_asset_host() {
        let asset = asset_name(ToolKind::YtDlp).expect("asset");
        let asset_for_server = asset.to_string();
        let server = spawn_server(move |path, stream| {
            if path == "/yt-dlp" {
                let url = format!("https://evil.example/{asset_for_server}");
                let body = release_json(
                    "v1.0.0",
                    &asset_for_server,
                    &url,
                    Some(&format!("sha256:{}", "a".repeat(64))),
                );
                respond(stream, "application/json", &body);
            } else {
                respond(stream, "text/plain", b"not found");
            }
        });
        let config = test_config(&server.base);
        let cancel = CancellationToken::new();
        let error = fetch_latest_release(&config, ToolKind::YtDlp, &cancel)
            .await
            .expect_err("must reject");
        assert_eq!(error.code, ErrorCode::ToolUpdate);
    }

    #[tokio::test]
    async fn wrong_hash_keeps_old_version_and_removes_temp_file() {
        let old_binary = b"old-version".to_vec();
        let new_binary = b"tampered-version".to_vec();
        let wrong_hash = sha256_hex(b"something-else");
        let asset = asset_name(ToolKind::YtDlp).expect("asset");
        let base_for_server = Arc::new(std::sync::Mutex::new(String::new()));
        let base_clone = base_for_server.clone();
        let asset_clone = asset.to_string();
        let wrong_hash_clone = wrong_hash.clone();
        let new_binary_clone = new_binary.clone();
        let server = spawn_server(move |path, stream| {
            let base = base_clone.lock().unwrap().clone();
            if path == "/yt-dlp" {
                let url = format!("{base}/{asset_clone}");
                let body = release_json(
                    "v2.0.0",
                    &asset_clone,
                    &url,
                    Some(&format!("sha256:{wrong_hash_clone}")),
                );
                respond(stream, "application/json", &body);
            } else if path == format!("/{asset_clone}") {
                respond(stream, "application/octet-stream", &new_binary_clone);
            } else {
                respond(stream, "text/plain", b"not found");
            }
        });
        *base_for_server.lock().unwrap() = server.base.clone();
        let config = test_config(&server.base);
        std::fs::create_dir_all(&config.tools_dir).expect("tools dir");
        let target = config.target_path(ToolKind::YtDlp);
        std::fs::write(&target, &old_binary).expect("write old");
        let cancel = CancellationToken::new();
        let release = fetch_latest_release(&config, ToolKind::YtDlp, &cancel)
            .await
            .expect("release");
        let error = download_and_install(&config, ToolKind::YtDlp, &release, &cancel, |_| {})
            .await
            .expect_err("checksum must fail");
        assert_eq!(error.code, ErrorCode::ToolChecksum);
        assert_eq!(std::fs::read(&target).expect("old intact"), old_binary);
        let leftovers: Vec<_> = std::fs::read_dir(&config.tools_dir)
            .expect("read tools dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ToolKind::YtDlp.binary_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn cancel_during_download_removes_temp_and_keeps_old_version() {
        let old_binary = b"old-version".to_vec();
        let asset = asset_name(ToolKind::YtDlp).expect("asset");
        let asset_clone = asset.to_string();
        let server = spawn_server(move |path, stream| {
            if path == format!("/{asset_clone}") {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
                if stream.write_all(head.as_bytes()).is_err() {
                    return;
                }
                let chunk = [7u8; 4096];
                for _ in 0..256 {
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                respond(stream, "text/plain", b"not found");
            }
        });
        let config = test_config(&server.base);
        std::fs::create_dir_all(&config.tools_dir).expect("tools dir");
        let target = config.target_path(ToolKind::YtDlp);
        std::fs::write(&target, &old_binary).expect("write old");
        let release = CachedRelease {
            tool: ToolKind::YtDlp,
            tag: "v2.0.0".into(),
            version: "2.0.0".into(),
            asset_name: asset.into(),
            asset_url: format!("{}/{}", server.base, asset),
            sha256: sha256_hex(&[7u8; 4096]),
        };
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let config_clone = config.clone();
        let task = tokio::spawn(async move {
            download_and_install(
                &config_clone,
                ToolKind::YtDlp,
                &release,
                &cancel_task,
                |_| {},
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("timeout")
            .expect("join");
        assert_eq!(result.expect_err("cancelled").code, ErrorCode::Cancelled);
        assert_eq!(std::fs::read(&target).expect("old intact"), old_binary);
        let leftovers: Vec<_> = std::fs::read_dir(&config.tools_dir)
            .expect("read tools dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ToolKind::YtDlp.binary_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn redirect_to_untrusted_host_is_rejected() {
        let asset = asset_name(ToolKind::YtDlp).expect("asset");
        let asset_for_server = asset.to_string();
        let server = spawn_server(move |path, stream| {
            if path == format!("/{asset_for_server}") {
                let head = format!(
                    "HTTP/1.1 302 Found\r\nLocation: https://example.com/{asset_for_server}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
            } else {
                respond(stream, "text/plain", b"not found");
            }
        });
        let config = test_config(&server.base);
        let release = CachedRelease {
            tool: ToolKind::YtDlp,
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            asset_name: asset.into(),
            asset_url: format!("{}/{}", server.base, asset),
            sha256: sha256_hex(b"payload"),
        };
        let cancel = CancellationToken::new();
        let error = download_and_install(&config, ToolKind::YtDlp, &release, &cancel, |_| {})
            .await
            .expect_err("redirect must be rejected");
        assert_eq!(error.code, ErrorCode::ToolUpdate);
    }
}
