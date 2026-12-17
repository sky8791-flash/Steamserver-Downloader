//! GitHub release updates, streamed SHA-256 verification, and helper hand-off.
//!
//! This module never overwrites a running executable. It downloads into
//! `data/updates/` and persists an update session; a separately launched helper
//! waits for the main process, backs up/replaces program files, and checks a
//! session-specific ready marker before committing or rolling back.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{SecondsFormat, Utc};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::UpdateChannel;
use crate::VERSION;

pub const REPOSITORY: &str = "sky8791-flash/Steamserver-Downloader";
const USER_AGENT: &str = concat!("Steamserver-Downloader/", env!("CARGO_PKG_VERSION"));
const DOWNLOAD_BUFFER_SIZE: usize = 64 * 1024;
pub const DEFAULT_HEALTH_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEFAULT_PROCESS_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_STABLE_WINDOW: Duration = Duration::from_secs(2);
pub const HELP_TEXT: &str = "\
Steamserver-Downloader

Usage:
  steamserver-downloader.exe
      Open the desktop application.
  steamserver-downloader.exe --help
      Show this help.

Updater helper options are reserved for the application itself:
  --session <path> --parent-pid <pid> [--wait-seconds N] [--health-seconds N]
  [--stable-seconds N] [--launch]
  --mark-ready --session <path>
  --rollback --session <path>";

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("updater I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("GitHub request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("GitHub returned invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("GitHub API error {status}: {message}")]
    GitHub { status: u16, message: String },
    #[error("invalid update configuration: {0}")]
    Configuration(String),
    #[error("no Windows release asset matches an .exe file")]
    MissingAsset,
    #[error("release does not contain a usable SHA-256 checksum")]
    MissingChecksum,
    #[error("invalid SHA-256 checksum: {0}")]
    InvalidChecksum(String),
    #[error("invalid semantic version: {0}")]
    InvalidVersion(String),
    #[error("downloaded SHA-256 mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("update session is in an invalid state: {0}")]
    InvalidState(String),
    #[error("update helper failed: {0}")]
    Helper(String),
    #[error("update helper process could not be launched: {0}")]
    HelperLaunch(io::Error),
    #[error("update download paused")]
    Paused,
}

/// Repository coordinates accepted as `owner/repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

impl Repository {
    pub fn parse(value: &str) -> Result<Self, UpdateError> {
        let mut parts = value.split('/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(owner), Some(name), None)
                if !owner.trim().is_empty()
                    && !name.trim().is_empty()
                    && owner.trim() == owner
                    && name.trim() == name =>
            {
                Ok(Self {
                    owner: owner.to_owned(),
                    name: name.to_owned(),
                })
            }
            _ => Err(UpdateError::Configuration(format!(
                "repository must have the form owner/repo, got {value:?}"
            ))),
        }
    }

    pub fn as_str(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// Minimal GitHub Release representation needed by the updater.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub name: Option<String>,
    pub body: Option<String>,
    pub html_url: Option<String>,
    pub draft: bool,
    pub prerelease: bool,
    pub published_at: Option<String>,
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default, rename = "url")]
    pub api_url: Option<String>,
    pub browser_download_url: String,
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
}

impl Release {
    /// Select the signed/portable Windows installer executable, excluding any
    /// update helper executable. Asset names may include an architecture suffix.
    pub fn windows_exe(&self) -> Option<&ReleaseAsset> {
        self.assets
            .iter()
            .filter(|asset| is_windows_executable(&asset.name))
            .max_by_key(|asset| {
                let name = asset.name.to_ascii_lowercase();
                let score = if name.contains("win-x64") || name.contains("windows-x64") {
                    3
                } else if name.contains("x64") || name.contains("amd64") || name.contains("win64") {
                    2
                } else if name.contains("portable") {
                    1
                } else {
                    0
                };
                (score, asset.size)
            })
    }

    /// Checksum published in the release metadata itself (GitHub's
    /// `assets[].digest`). Checksum *assets* are downloaded separately by
    /// [`expected_checksum`] because their contents are not part of the API JSON.
    pub fn checksum_for(&self, asset_name: &str) -> Option<String> {
        self.assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .and_then(|asset| asset.digest.as_deref())
            .and_then(|digest| {
                digest
                    .split_once(':')
                    .filter(|(kind, _)| kind.eq_ignore_ascii_case("sha256"))
                    .map(|(_, value)| value)
            })
            .and_then(|value| normalize_sha256(value).ok())
    }

    pub fn version_is_newer(&self, current: &str) -> Result<bool, UpdateError> {
        let remote = self.tag_name.trim_start_matches('v');
        let current = parse_version(current).map_err(UpdateError::InvalidVersion)?;
        let remote = parse_version(remote).map_err(UpdateError::InvalidVersion)?;
        compare_versions(&remote, &current).map(|order| order.is_gt())
    }
}

fn is_windows_executable(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".exe")
        && !name.contains("helper")
        && !name.contains("updater")
        && (name.contains("steamserver-downloader")
            || name.contains("portable")
            || name.contains("win-x64")
            || name.contains("windows-x64"))
}

fn is_checksum_asset(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".sha256")
        || name.ends_with(".sha256sum")
        || name.ends_with("checksums.txt")
        || name == "sha256sums.txt"
}

/// GitHub REST client. Requests use HTTPS and a recognizable user agent.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    http: Client,
    repository: Repository,
    api_base: String,
}

impl GitHubClient {
    pub fn new(repository: impl Into<String>) -> Result<Self, UpdateError> {
        Self::with_proxy(repository, None)
    }

    pub fn with_proxy(
        repository: impl Into<String>,
        proxy_url: Option<&str>,
    ) -> Result<Self, UpdateError> {
        let repository = Repository::parse(&repository.into())?;
        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30));
        if let Some(proxy_url) = proxy_url.map(str::trim).filter(|value| !value.is_empty()) {
            builder = builder.proxy(reqwest::Proxy::all(proxy_url).map_err(|error| {
                UpdateError::Configuration(format!("invalid proxy URL {proxy_url:?}: {error}"))
            })?);
        }
        let http = builder.build()?;
        Ok(Self {
            http,
            repository,
            api_base: "https://api.github.com".to_owned(),
        })
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn with_api_base(repository: &str, api_base: &str) -> Result<Self, UpdateError> {
        Ok(Self {
            http: Client::builder().user_agent(USER_AGENT).build()?,
            repository: Repository::parse(repository)?,
            api_base: api_base.trim_end_matches('/').to_owned(),
        })
    }

    pub async fn latest_release(&self) -> Result<Release, UpdateError> {
        let release: Release = self
            .get(&format!(
                "{}/repos/{}/releases/latest",
                self.api_base,
                self.repository.as_str()
            ))
            .await?;
        if release.draft || release.prerelease {
            return Err(UpdateError::Configuration(
                "latest release endpoint returned a draft or prerelease".into(),
            ));
        }
        Ok(release)
    }

    /// Stable follows GitHub's `/releases/latest`. Preview takes the newest
    /// published (including prerelease) entry from the release list.
    pub async fn release_for_channel(
        &self,
        channel: UpdateChannel,
    ) -> Result<Release, UpdateError> {
        match channel {
            UpdateChannel::Stable => self.latest_release().await,
            UpdateChannel::Preview => self
                .releases(20)
                .await?
                .into_iter()
                .find(|release| !release.draft)
                .ok_or_else(|| {
                    UpdateError::Configuration("no published release is available".into())
                }),
        }
    }

    pub async fn releases(&self, per_page: u32) -> Result<Vec<Release>, UpdateError> {
        if per_page == 0 || per_page > 100 {
            return Err(UpdateError::Configuration(
                "GitHub releases per_page must be between 1 and 100".into(),
            ));
        }
        self.get(&format!(
            "{}/repos/{}/releases?per_page={per_page}",
            self.api_base,
            self.repository.as_str()
        ))
        .await
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, UpdateError> {
        let response = self
            .http
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let message = read_limited_text(response, 64 * 1024)
                .await
                .unwrap_or_else(|_| "empty GitHub error response".into());
            return Err(UpdateError::GitHub {
                status: status.as_u16(),
                message,
            });
        }
        Ok(response.json().await?)
    }

    /// Download a release executable while hashing its bytes, then atomically
    /// move it to `data/updates/<tag>/<asset>` on a checksum match.
    pub async fn download_release(
        &self,
        release: &Release,
        data_dir: &Path,
    ) -> Result<DownloadedRelease, UpdateError> {
        download_and_verify(self, release, data_dir, None, None).await
    }
}

#[derive(Debug, Clone)]
pub struct DownloadedRelease {
    pub release: Release,
    pub asset: ReleaseAsset,
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
}

/// Progress callback is synchronous and must remain lightweight.
pub type DownloadProgress<'a> = dyn Fn(u64, u64) + Send + Sync + 'a;

/// Pause switch shared between the UI and a running download. The download
/// checks it between chunks, stops reading, and keeps the partial file so a
/// later attempt can continue with an HTTP range request.
#[derive(Debug, Clone, Default)]
pub struct DownloadGate {
    paused: Arc<AtomicBool>,
}

impl DownloadGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

pub async fn download_and_verify(
    client: &GitHubClient,
    release: &Release,
    data_dir: &Path,
    progress: Option<&DownloadProgress<'_>>,
    gate: Option<&DownloadGate>,
) -> Result<DownloadedRelease, UpdateError> {
    let asset = release.windows_exe().ok_or(UpdateError::MissingAsset)?;
    let expected = expected_checksum(client, release, asset).await?;
    let expected = normalize_sha256(&expected)?;
    let download_url = asset
        .api_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .unwrap_or(&asset.browser_download_url);
    let target_dir = data_dir
        .join("updates")
        .join(safe_component(&release.tag_name)?);
    fs::create_dir_all(&target_dir)?;
    // A stable name so a paused or interrupted download can be resumed by a
    // later attempt; the in-flight guard in the UI allows only one at a time.
    let temporary = target_dir.join(format!(".{}.part", safe_component(&asset.name)?));
    let target = target_dir.join(safe_component(&asset.name)?);
    download_with_resume(
        client,
        download_url,
        &temporary,
        &expected,
        asset.size,
        progress,
        gate,
    )
    .await?;
    replace_existing_file(&temporary, &target)?;
    let size = fs::metadata(&target)?.len();
    Ok(DownloadedRelease {
        release: release.clone(),
        asset: asset.clone(),
        path: target,
        sha256: expected,
        size,
    })
}

/// Stream the asset into `temporary`, resuming from whatever complete bytes
/// are already on disk. A stale partial that no longer matches the checksum is
/// discarded once and retried from scratch. Pausing keeps the partial file.
async fn download_with_resume(
    client: &GitHubClient,
    download_url: &str,
    temporary: &Path,
    expected: &str,
    expected_size: u64,
    progress: Option<&DownloadProgress<'_>>,
    gate: Option<&DownloadGate>,
) -> Result<(), UpdateError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let existing = match fs::metadata(temporary) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let existing = if existing > expected_size && expected_size > 0 {
            let _ = fs::remove_file(temporary);
            0
        } else {
            existing
        };
        let mut request = client
            .http
            .get(download_url)
            .header("Accept", "application/octet-stream");
        if existing > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        }
        let response = request.send().await?;
        let status = response.status();
        let resume_from = if existing > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
            existing
        } else if existing > 0
            && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
            && existing == expected_size
        {
            // The partial file already holds the whole asset; verify it as-is.
            match verify_existing_file(temporary, expected, expected_size) {
                Ok(()) => return Ok(()),
                Err(_) => {
                    let _ = fs::remove_file(temporary);
                    continue;
                }
            }
        } else if status.is_success() {
            // 200: a fresh download, or the server ignored the range header.
            0
        } else {
            return Err(UpdateError::GitHub {
                status: status.as_u16(),
                message: "release asset download failed".into(),
            });
        };
        if resume_from == 0 && existing > 0 {
            let _ = fs::remove_file(temporary);
        }
        let mut stream = response.bytes_stream();
        let result = stream_to_hashed_file_inner(
            &mut stream,
            temporary,
            expected,
            expected_size,
            progress,
            gate,
            resume_from,
        )
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(UpdateError::Paused) => return Err(UpdateError::Paused),
            Err(error) => {
                if attempt == 1 && resume_from > 0 {
                    // A resumed file that does not verify is stale; retry once
                    // from zero before reporting the failure.
                    let _ = fs::remove_file(temporary);
                    continue;
                }
                let _ = fs::remove_file(temporary);
                return Err(error);
            }
        }
    }
}

fn verify_existing_file(
    path: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<(), UpdateError> {
    let bytes = fs::read(path)?;
    if expected_size != 0 && bytes.len() as u64 != expected_size {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.into(),
            actual: format!("asset size {}, expected {expected_size}", bytes.len()),
        });
    }
    let actual = hex_lower(&Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.into(),
            actual,
        });
    }
    Ok(())
}

async fn expected_checksum(
    client: &GitHubClient,
    release: &Release,
    asset: &ReleaseAsset,
) -> Result<String, UpdateError> {
    if let Some(checksum) = release.checksum_for(&asset.name) {
        return normalize_sha256(&checksum);
    }
    if let Some(digest) = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
    {
        return normalize_sha256(digest);
    }
    for checksum_asset in release
        .assets
        .iter()
        .filter(|asset| is_checksum_asset(&asset.name))
    {
        if checksum_asset.size > 1024 * 1024 {
            return Err(UpdateError::Configuration(format!(
                "checksum asset {} exceeds the 1 MiB safety limit",
                checksum_asset.name
            )));
        }
        let checksum_url = checksum_asset
            .api_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(&checksum_asset.browser_download_url);
        let response = client
            .http
            .get(checksum_url)
            .header("Accept", "application/octet-stream")
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(UpdateError::GitHub {
                status: response.status().as_u16(),
                message: format!("checksum asset {} download failed", checksum_asset.name),
            });
        }
        let content = read_limited_text(response, 1024 * 1024).await?;
        if let Some(checksum) = checksum_for_asset(&content, &asset.name) {
            return normalize_sha256(&checksum);
        }
    }
    Err(UpdateError::MissingChecksum)
}

async fn read_limited_text(
    response: reqwest::Response,
    limit: usize,
) -> Result<String, UpdateError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(UpdateError::Configuration(format!(
            "HTTP response exceeds the {limit}-byte safety limit"
        )));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(UpdateError::Configuration(format!(
                "HTTP response exceeds the {limit}-byte safety limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
async fn stream_to_hashed_file<S, B>(
    stream: &mut S,
    path: &Path,
    expected_sha256: &str,
    expected_size: u64,
    progress: Option<&DownloadProgress<'_>>,
) -> Result<(), UpdateError>
where
    S: futures_util::Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    let result = stream_to_hashed_file_inner(
        stream,
        path,
        expected_sha256,
        expected_size,
        progress,
        None,
        0,
    )
    .await;
    if result.is_err() {
        // Unverified bytes are never left behind: a checksum or I/O failure
        // removes the file so a later step cannot accidentally publish it.
        let _ = fs::remove_file(path);
    }
    result
}

async fn stream_to_hashed_file_inner<S, B>(
    stream: &mut S,
    path: &Path,
    expected_sha256: &str,
    expected_size: u64,
    progress: Option<&DownloadProgress<'_>>,
    gate: Option<&DownloadGate>,
    resume_from: u64,
) -> Result<(), UpdateError>
where
    S: futures_util::Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    // `resume_from == 0` starts a fresh file and truncates whatever was there;
    // a positive value appends to the bytes already on disk, which are hashed
    // first so the final checksum still covers the whole asset.
    let mut hasher = Sha256::new();
    let mut written = resume_from;
    let mut file = if resume_from == 0 {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?
    } else {
        let mut existing = File::open(path)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut hashed = 0u64;
        loop {
            let count = io::Read::read(&mut existing, &mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            hashed += count as u64;
        }
        if hashed != resume_from {
            return Err(UpdateError::ChecksumMismatch {
                expected: expected_sha256.into(),
                actual: format!("partial file has {hashed} bytes, expected {resume_from}"),
            });
        }
        drop(existing);
        OpenOptions::new().append(true).open(path)?
    };
    let mut last_report = std::time::Instant::now();
    loop {
        if gate.is_some_and(DownloadGate::is_paused) {
            return Err(UpdateError::Paused);
        }
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk?;
        let chunk = chunk.as_ref();
        if expected_size != 0 && written + chunk.len() as u64 > expected_size {
            return Err(UpdateError::ChecksumMismatch {
                expected: expected_sha256.into(),
                actual: format!("asset exceeded declared size {expected_size}"),
            });
        }
        file.write_all(chunk)?;
        hasher.update(chunk);
        written += chunk.len() as u64;
        if let Some(progress) = progress {
            if last_report.elapsed() >= Duration::from_millis(100) {
                progress(written, expected_size);
                last_report = std::time::Instant::now();
            }
        }
    }
    if let Some(progress) = progress {
        progress(written, expected_size);
    }
    file.flush()?;
    file.sync_all()?;
    if expected_size != 0 && written != expected_size {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.into(),
            actual: format!("asset size {written}, expected {expected_size}"),
        });
    }
    let actual = hex_lower(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(UpdateError::ChecksumMismatch {
            expected: expected_sha256.into(),
            actual,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    Downloading,
    Verifying,
    WaitingForExit,
    BackingUp,
    Replacing,
    HealthChecking,
    Completed,
    RollingBack,
    RolledBack,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateSession {
    pub schema_version: u32,
    pub session_id: String,
    pub phase: UpdatePhase,
    pub from_version: String,
    pub to_version: String,
    pub old_exe: PathBuf,
    pub new_exe: PathBuf,
    pub backup_exe: PathBuf,
    pub ready_marker: PathBuf,
    pub expected_sha256: String,
    #[serde(default)]
    pub old_exe_sha256: Option<String>,
    #[serde(default)]
    pub backup_sha256: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub result_reported: bool,
}

impl UpdateSession {
    pub fn new(
        data_dir: &Path,
        downloaded: &DownloadedRelease,
        current_exe: &Path,
    ) -> Result<Self, UpdateError> {
        let current_exe = if current_exe.is_absolute() {
            current_exe.to_owned()
        } else {
            std::env::current_dir()?.join(current_exe)
        };
        let new_exe = if downloaded.path.is_absolute() {
            downloaded.path.clone()
        } else {
            std::env::current_dir()?.join(&downloaded.path)
        };
        let session_id = uuid::Uuid::new_v4().to_string();
        let helpers = data_dir.join("updater");
        fs::create_dir_all(&helpers)?;
        let session_id_safe = safe_component(&session_id)?;
        let file_name = current_exe
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                UpdateError::Configuration("current EXE has no valid file name".into())
            })?;
        let backup_exe = helpers.join(format!(
            "{}.{}.backup.exe",
            safe_component(file_name)?,
            session_id_safe
        ));
        let ready_marker = helpers.join(format!("{session_id_safe}.ready"));
        let now = now_string();
        Ok(Self {
            schema_version: 1,
            phase: UpdatePhase::Downloading,
            session_id,
            from_version: VERSION.to_owned(),
            to_version: downloaded.release.tag_name.clone(),
            old_exe: current_exe.to_owned(),
            new_exe,
            backup_exe,
            ready_marker,
            expected_sha256: downloaded.sha256.clone(),
            old_exe_sha256: file_sha256(&current_exe).ok(),
            backup_sha256: None,
            started_at: now.clone(),
            updated_at: now,
            failure_reason: None,
            result_reported: false,
        })
    }

    pub fn touch(&mut self) {
        self.updated_at = now_string();
    }

    pub fn fail(&mut self, reason: impl Into<String>) {
        self.phase = UpdatePhase::Failed;
        self.failure_reason = Some(reason.into());
        self.touch();
    }

    /// Main-process startup calls this only after its window is initialized and
    /// only for the session this process was launched to health-check.
    pub fn mark_ready(&mut self) -> Result<(), UpdateError> {
        if self.phase != UpdatePhase::HealthChecking {
            return Err(UpdateError::InvalidState(format!(
                "session {} is not waiting for a health check",
                self.session_id
            )));
        }
        let bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "session_id": self.session_id,
            "ready_at": now_string(),
        }))?;
        atomic_write(&self.ready_marker, &bytes)
    }
}

/// Atomic JSON persistence for the update session.
#[derive(Debug, Clone)]
pub struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("updater").join("update-session.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Construct from an explicit helper session path. Its parent must be the
    /// application's `data/updater` directory.
    pub fn from_session_path(session_path: &Path) -> Self {
        let data_dir = session_path
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        Self::new(data_dir)
    }

    pub fn load(&self) -> Result<Option<UpdateSession>, UpdateError> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let session: UpdateSession = serde_json::from_slice(&bytes)?;
                if session.schema_version != 1 {
                    return Err(UpdateError::InvalidState(format!(
                        "unsupported update session schema {}",
                        session.schema_version
                    )));
                }
                Ok(Some(session))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, session: &UpdateSession) -> Result<(), UpdateError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(session)?;
        atomic_write(&self.path, &bytes)
    }

    pub fn clear(&self) -> Result<(), UpdateError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::fsutil::replace_existing(path, bytes).map_err(Into::into)
}

fn replace_existing_file(source: &Path, target: &Path) -> Result<(), UpdateError> {
    // The backup name must be unique per replace. A fixed ".exe.old" name
    // collides with the helper's own running image: after the first replace
    // the helper lives inside that file, so deleting it (and every later
    // REPLACE_EXISTING rename onto it) fails with ACCESS_DENIED forever. That
    // exact collision broke the v0.1.4 rollback on real hardware.
    let backup = target.with_extension(format!(
        "{}.{}.old",
        target
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("exe"),
        uuid::Uuid::new_v4()
    ));
    let mut had_old = false;
    match rename_with_retry(target, &backup) {
        Ok(()) => had_old = true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            let message = format!(
                "rollback/move of current exe {target:?} to {backup:?} failed after retries: {error}"
            );
            return Err(UpdateError::Helper(message));
        }
    }
    if let Err(error) = rename_with_retry(source, target) {
        // Restore the old file. If that also fails, the backup is the only
        // remaining copy and is deliberately left on disk for manual recovery.
        if had_old {
            if fs::rename(&backup, target).is_ok() {
                return Err(error.into());
            }
            return Err(UpdateError::Helper(format!(
                "failed to publish {target:?} and to restore its backup {backup:?}: {error}"
            )));
        }
        return Err(UpdateError::Helper(format!(
            "publishing {target:?} from {source:?} failed after retries: {error}"
        )));
    }
    if had_old {
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

/// The replaced executable's former image cannot be deleted while the update
/// helper still runs from it, so every successful update leaves one backup
/// behind next to the program file. Once no process runs from it (always true
/// for the next main-process launch) it is pure garbage.
pub fn cleanup_stale_backups(exe_dir: &Path, executable_name: &str) -> usize {
    let Ok(entries) = fs::read_dir(exe_dir) else {
        return 0;
    };
    let prefix = format!("{}.", executable_name.to_ascii_lowercase());
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let lower = name.to_ascii_lowercase();
        if lower.starts_with(&prefix)
            && lower.ends_with(".old")
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Remove old downloaded update assets while preserving the asset referenced by
/// an in-flight update session. Empty tag directories are removed as well.
pub fn cleanup_old_update_downloads(
    updates_dir: &Path,
    retention: Duration,
    keep: Option<&Path>,
) -> usize {
    if !updates_dir.is_dir() {
        return 0;
    }
    let cutoff = SystemTime::now()
        .checked_sub(retention)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut removed = 0usize;
    let Ok(tags) = fs::read_dir(updates_dir) else {
        return 0;
    };
    for tag in tags.flatten() {
        if !tag.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(tag.path()) else {
            continue;
        };
        for file in files.flatten() {
            if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            if keep.is_some_and(|keep| keep == file.path()) {
                continue;
            }
            let old = file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified < cutoff);
            if old && fs::remove_file(file.path()).is_ok() {
                removed += 1;
            }
        }
        let _ = fs::remove_dir(tag.path());
    }
    removed
}

/// A freshly terminated process or an antivirus scan can hold an image handle
/// for a moment after the helper killed the unhealthy child. The rename then
/// fails with a sharing violation; a bounded retry absorbs that window without
/// masking permanent failures. The real-machine rollback failure in v0.1.4 hit
/// exactly this window.
fn rename_with_retry(source: &Path, target: &Path) -> io::Result<()> {
    const ATTEMPTS: usize = 20;
    for attempt in 0..ATTEMPTS {
        match fs::rename(source, target) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(error),
            Err(error) if attempt + 1 < ATTEMPTS => {
                tracing::debug!(
                    source = %source.display(),
                    target = %target.display(),
                    %error,
                    "rename failed; retrying"
                );
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("retry loop returns on the final attempt")
}

fn safe_component(value: &str) -> Result<&str, UpdateError> {
    if value.is_empty() || value == "." || value == ".." || value.contains(['/', '\\', ':']) {
        return Err(UpdateError::Configuration(format!(
            "unsafe path component {value:?}"
        )));
    }
    Ok(value)
}

fn now_string() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}

pub fn normalize_sha256(value: &str) -> Result<String, UpdateError> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidChecksum(value.into()));
    }
    Ok(normalized)
}

fn checksum_for_asset(content: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.to_ascii_lowercase();
    content.lines().find_map(|line| {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let (digest, name) = line.split_once(char::is_whitespace).or_else(|| {
            // `sha256sum`-style output may separate digest and name with `*`.
            line.split_once('*').filter(|(left, _)| left.len() == 64)
        })?;
        if !digest.eq_ignore_ascii_case("sha256") && digest.contains(':') {
            return None;
        }
        let name = name.trim().trim_start_matches('*').trim_start_matches("./");
        if name.to_ascii_lowercase() == target || name.rsplit('/').next() == Some(asset_name) {
            normalize_sha256(digest).ok()
        } else {
            None
        }
    })
}

/// Parse stable/prerelease semantic versions without adding a semver dependency.
fn parse_version(value: &str) -> Result<(u64, u64, u64, Vec<String>), String> {
    let value = value.trim();
    let value = value.strip_prefix(['v', 'V']).unwrap_or(value);
    let (core, suffix) = value
        .split_once('-')
        .map_or((value, ""), |(core, suffix)| (core, suffix));
    let mut parts = core.split('.');
    let parse_part = |value: &str, name: &str| -> Result<u64, String> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("bad {name}"));
        }
        value.parse().map_err(|_| format!("bad {name}"))
    };
    let major = parse_part(parts.next().unwrap_or(""), "major")?;
    let minor = parse_part(parts.next().unwrap_or(""), "minor")?;
    let patch = parse_part(parts.next().unwrap_or(""), "patch")?;
    if parts.next().is_some() {
        return Err("too many version components".into());
    }
    let suffix = suffix.split('+').next().unwrap_or("");
    if !suffix.is_empty()
        && !suffix.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err("bad prerelease identifier".into());
    }
    let prerelease = if suffix.is_empty() {
        Vec::new()
    } else {
        suffix.split('.').map(str::to_owned).collect()
    };
    Ok((major, minor, patch, prerelease))
}

fn compare_versions(
    left: &(u64, u64, u64, Vec<String>),
    right: &(u64, u64, u64, Vec<String>),
) -> Result<std::cmp::Ordering, UpdateError> {
    let core_order = (left.0, left.1, left.2).cmp(&(right.0, right.1, right.2));
    if core_order != std::cmp::Ordering::Equal {
        return Ok(core_order);
    }
    // A release version outranks any prerelease of the same core version.
    match (left.3.is_empty(), right.3.is_empty()) {
        (true, true) => return Ok(std::cmp::Ordering::Equal),
        (true, false) => return Ok(std::cmp::Ordering::Greater),
        (false, true) => return Ok(std::cmp::Ordering::Less),
        (false, false) => {}
    }
    for (left, right) in left.3.iter().zip(&right.3) {
        let order = match (left.parse::<u64>(), right.parse::<u64>()) {
            (Ok(left), Ok(right)) => left.cmp(&right),
            _ => left.cmp(right),
        };
        if order != std::cmp::Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(left.3.len().cmp(&right.3.len()))
}

#[derive(Debug, Clone)]
pub struct HelperPlan {
    pub helper_path: PathBuf,
    pub session_path: PathBuf,
    pub parent_pid: u32,
    pub process_wait_timeout: Duration,
    pub health_timeout: Duration,
    pub stable_window: Duration,
    pub launch_new_exe: bool,
}

impl HelperPlan {
    /// Build the plan for the currently running executable: the helper is this
    /// same binary, the parent is this process, and the new build is launched
    /// once the replacement succeeded so it can write its ready marker.
    pub fn for_current_executable(session_path: &Path) -> Result<Self, UpdateError> {
        let helper_path = std::env::current_exe()?;
        Ok(Self {
            helper_path,
            session_path: session_path.to_path_buf(),
            parent_pid: std::process::id(),
            process_wait_timeout: DEFAULT_PROCESS_WAIT_TIMEOUT,
            health_timeout: DEFAULT_HEALTH_TIMEOUT,
            stable_window: DEFAULT_STABLE_WINDOW,
            launch_new_exe: true,
        })
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.helper_path);
        command
            .arg("--session")
            .arg(&self.session_path)
            .arg("--parent-pid")
            .arg(self.parent_pid.to_string())
            .arg("--wait-seconds")
            .arg(self.process_wait_timeout.as_secs().to_string())
            .arg("--health-seconds")
            .arg(self.health_timeout.as_secs().to_string())
            .arg("--stable-seconds")
            .arg(self.stable_window.as_secs().to_string());
        if self.launch_new_exe {
            command.arg("--launch");
        }
        command
    }

    /// Launch the helper as an independent process and return immediately.
    pub fn spawn(&self) -> Result<u32, UpdateError> {
        let mut command = self.command();
        command.stdin(Stdio::null());
        let log_path = self
            .session_path
            .parent()
            .and_then(Path::parent)
            .map(|data| data.join("logs").join("update-helper.log"));
        let log = log_path.and_then(|path| {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).ok()?;
            }
            OpenOptions::new().create(true).append(true).open(path).ok()
        });
        if let Some(log) = log {
            let stderr = log
                .try_clone()
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            command.stdout(Stdio::from(log)).stderr(stderr);
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let child = command.spawn().map_err(UpdateError::HelperLaunch)?;
        Ok(child.id())
    }
}

#[derive(Debug)]
pub enum HelperCommand {
    /// Internal helper mode; arguments come from the helper command line.
    Run(HelperArguments),
    /// Ask the main process to write a ready marker for this session.
    MarkReady { session_path: PathBuf },
    /// Roll back the current update session.
    Rollback { session_path: PathBuf },
    /// Print command-line help and exit without starting the GUI.
    Help,
}

#[derive(Debug, Clone)]
pub struct HelperArguments {
    pub session_path: PathBuf,
    pub parent_pid: u32,
    pub wait_timeout: Duration,
    pub health_timeout: Duration,
    pub stable_window: Duration,
    pub launch: bool,
}

/// Parse helper/main-process CLI arguments. The binary crate should invoke this
/// from `main` before constructing the GUI.
pub fn parse_cli<I, S>(arguments: I) -> Result<Option<HelperCommand>, UpdateError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = arguments
        .into_iter()
        .skip(1)
        .map(|arg| arg.as_ref().to_owned());
    let mut session_path = None;
    let mut explicit_session_path = false;
    let mut parent_pid = None;
    let mut wait_seconds = DEFAULT_PROCESS_WAIT_TIMEOUT.as_secs();
    let mut health_seconds = DEFAULT_HEALTH_TIMEOUT.as_secs();
    let mut stable_seconds = DEFAULT_STABLE_WINDOW.as_secs();
    let mut launch = false;
    let mut mark_ready = false;
    let mut rollback = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => {
                session_path = Some(PathBuf::from(args.next().ok_or_else(|| {
                    UpdateError::Configuration("--session requires a path".into())
                })?));
                explicit_session_path = true;
            }
            "--parent-pid" => {
                parent_pid = Some(
                    args.next()
                        .ok_or_else(|| {
                            UpdateError::Configuration("--parent-pid requires a number".into())
                        })?
                        .parse::<u32>()
                        .map_err(|_| {
                            UpdateError::Configuration("--parent-pid requires a number".into())
                        })?,
                );
            }
            "--wait-seconds" => {
                wait_seconds = args
                    .next()
                    .ok_or_else(|| {
                        UpdateError::Configuration("--wait-seconds requires a number".into())
                    })?
                    .parse()
                    .map_err(|_| {
                        UpdateError::Configuration("--wait-seconds requires a number".into())
                    })?;
            }
            "--health-seconds" => {
                health_seconds = args
                    .next()
                    .ok_or_else(|| {
                        UpdateError::Configuration("--health-seconds requires a number".into())
                    })?
                    .parse()
                    .map_err(|_| {
                        UpdateError::Configuration("--health-seconds requires a number".into())
                    })?;
            }
            "--stable-seconds" => {
                stable_seconds = args
                    .next()
                    .ok_or_else(|| {
                        UpdateError::Configuration("--stable-seconds requires a number".into())
                    })?
                    .parse()
                    .map_err(|_| {
                        UpdateError::Configuration("--stable-seconds requires a number".into())
                    })?;
            }
            "--launch" => launch = true,
            "--mark-ready" => mark_ready = true,
            "--rollback" => rollback = true,
            "--help" | "-h" => return Ok(Some(HelperCommand::Help)),
            other => {
                return Err(UpdateError::Configuration(format!(
                    "unknown updater argument {other:?}"
                )))
            }
        }
    }
    let session_path = session_path.unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.parent()
                    .map(|parent| parent.join("data/updater/update-session.json"))
            })
            .unwrap_or_else(|| PathBuf::from("data/updater/update-session.json"))
    });
    if mark_ready && rollback {
        return Err(UpdateError::Configuration(
            "--mark-ready and --rollback are mutually exclusive".into(),
        ));
    }
    if mark_ready {
        return Ok(Some(HelperCommand::MarkReady { session_path }));
    }
    if rollback {
        return Ok(Some(HelperCommand::Rollback { session_path }));
    }
    if !explicit_session_path && parent_pid.is_none() {
        return Ok(None);
    }
    let parent_pid = parent_pid
        .ok_or_else(|| UpdateError::Configuration("helper requires --parent-pid".into()))?;
    Ok(Some(HelperCommand::Run(HelperArguments {
        session_path,
        parent_pid,
        wait_timeout: Duration::from_secs(wait_seconds),
        health_timeout: Duration::from_secs(health_seconds),
        stable_window: Duration::from_secs(stable_seconds),
        launch,
    })))
}

/// Execute the helper workflow. This function performs blocking waits and must
/// run in a dedicated helper process or background thread, never on the UI thread.
pub fn run_helper(arguments: HelperArguments) -> Result<(), UpdateError> {
    let parent_pid = arguments.parent_pid;
    run_helper_with(arguments, || {
        #[cfg(windows)]
        {
            process_exists(parent_pid)
        }
        #[cfg(not(windows))]
        {
            let _ = parent_pid;
            true
        }
    })
}

fn run_helper_with<F>(arguments: HelperArguments, mut parent_exists: F) -> Result<(), UpdateError>
where
    F: FnMut() -> bool,
{
    if arguments
        .session_path
        .file_name()
        .and_then(|name| name.to_str())
        != Some("update-session.json")
        || arguments
            .session_path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            != Some("updater")
    {
        return Err(UpdateError::Configuration(
            "helper session path must point to data/updater/update-session.json".into(),
        ));
    }
    let store = SessionStore::from_session_path(&arguments.session_path);
    let mut session = store.load()?.ok_or_else(|| {
        UpdateError::InvalidState(format!(
            "update session {} does not exist",
            arguments.session_path.display()
        ))
    })?;
    // A marker left over from an earlier helper run must never satisfy this
    // health check. It is cleared once, before the new process can write it;
    // the marker that appears later must carry this session's ID.
    let _ = fs::remove_file(&session.ready_marker);
    session.phase = UpdatePhase::WaitingForExit;
    session.touch();
    store.save(&session)?;
    let deadline = SystemTime::now() + arguments.wait_timeout;
    while parent_exists() {
        if SystemTime::now() >= deadline {
            session.fail("main process did not exit before helper timeout");
            store.save(&session)?;
            return Err(UpdateError::Helper(session.failure_reason.clone().unwrap()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let launched_child_slot = std::cell::RefCell::new(None);
    let result = (|| -> Result<(), UpdateError> {
        session.phase = UpdatePhase::Verifying;
        session.touch();
        store.save(&session)?;
        verify_file_sha256(&session.new_exe, &session.expected_sha256)?;
        session.phase = UpdatePhase::BackingUp;
        session.touch();
        store.save(&session)?;
        ensure_valid_backup(&mut session, &store)?;
        session.phase = UpdatePhase::Replacing;
        session.touch();
        store.save(&session)?;
        atomic_copy_verified(&session.new_exe, &session.old_exe, &session.expected_sha256)?;
        session.phase = UpdatePhase::HealthChecking;
        session.touch();
        store.save(&session)?;
        let health_deadline = SystemTime::now() + arguments.health_timeout;
        if arguments.launch {
            *launched_child_slot.borrow_mut() = Some(launch_program(&session.old_exe)?);
        }
        let mut marker_at = None;
        loop {
            if let Some(child) = launched_child_slot.borrow_mut().as_mut() {
                if let Some(status) = child.try_wait().map_err(UpdateError::HelperLaunch)? {
                    return Err(UpdateError::Helper(format!(
                        "new process exited during health check with {}",
                        status
                            .code()
                            .map_or_else(|| "a signal".into(), |code| code.to_string())
                    )));
                }
            }
            if marker_at.is_none()
                && ready_marker_is_valid(&session.ready_marker, &session.session_id)
            {
                marker_at = Some(SystemTime::now());
            }
            if let Some(at) = marker_at {
                if at.elapsed().unwrap_or_default() >= arguments.stable_window {
                    return Ok(());
                }
            }
            if SystemTime::now() >= health_deadline {
                return Err(UpdateError::Helper(
                    "new process did not remain healthy after its ready marker".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })();
    let mut launched_child = launched_child_slot.into_inner();
    // A healthy desktop process intentionally keeps running; dropping Child
    // detaches it while the new application owns its lifecycle.
    let _ = &launched_child;
    let health_result = result;
    if let Err(error) = health_result {
        let reason = error.to_string();
        if let Some(mut child) = launched_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if session.backup_exe.is_file() {
            // A rollback that itself fails must not leave the session parked in
            // rolling_back forever: the operator needs a terminal phase on disk
            // telling them the machine still runs the new build.
            let mut rollback_result = rollback_session(&mut session, &store, &reason);
            if rollback_result.is_err() {
                // The freshly terminated child may keep its image locked for a
                // few seconds; one more full attempt after a settle delay.
                std::thread::sleep(Duration::from_secs(1));
                rollback_result = rollback_session(&mut session, &store, &reason);
            }
            if let Err(rollback_error) = rollback_result {
                session.fail(format!("{reason}; rollback failed: {rollback_error}"));
                store.save(&session)?;
                return Err(rollback_error);
            }
        } else {
            session.fail(reason.clone());
            store.save(&session)?;
        }
        let _ = fs::remove_file(&session.ready_marker);
        return Err(error);
    }
    session.phase = UpdatePhase::Completed;
    session.failure_reason = None;
    session.result_reported = false;
    session.touch();
    store.save(&session)?;
    let _ = fs::remove_file(&session.new_exe);
    if let Some(parent) = session.new_exe.parent() {
        let _ = fs::remove_dir(parent);
    }
    let _ = fs::remove_file(&session.backup_exe);
    let _ = fs::remove_file(&session.ready_marker);
    Ok(())
}

/// A ready marker counts only when it exists and names this exact session; a
/// stale or foreign marker is ignored so the health check cannot be spoofed by
/// a leftover file.
fn ready_marker_is_valid(path: &Path, session_id: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .get("session_id")
                .and_then(|id| id.as_str())
                .map(str::to_owned)
        })
        .is_some_and(|id| id == session_id)
}

fn rollback_session(
    session: &mut UpdateSession,
    store: &SessionStore,
    reason: &str,
) -> Result<(), UpdateError> {
    session.phase = UpdatePhase::RollingBack;
    session.failure_reason = Some(reason.into());
    session.touch();
    store.save(session)?;
    let expected = session
        .backup_sha256
        .as_deref()
        .ok_or_else(|| UpdateError::Helper("rollback backup has no verified SHA-256".into()))?;
    verify_file_sha256(&session.backup_exe, expected)?;
    atomic_copy_verified(&session.backup_exe, &session.old_exe, expected)?;
    session.phase = UpdatePhase::RolledBack;
    session.touch();
    store.save(session)
}

/// Explicit rollback entry point for the updater CLI.
pub fn rollback(session_path: &Path) -> Result<(), UpdateError> {
    let store = SessionStore::from_session_path(session_path);
    let mut session = store
        .load()?
        .ok_or_else(|| UpdateError::InvalidState("update session does not exist".into()))?;
    rollback_session(&mut session, &store, "manual rollback requested")
}

/// Write the ready marker for the supplied session without constructing a GUI.
pub fn mark_ready(session_path: &Path) -> Result<(), UpdateError> {
    let mut session = SessionStore::from_session_path(session_path)
        .load()?
        .ok_or_else(|| UpdateError::InvalidState("update session does not exist".into()))?;
    session.mark_ready()
}

fn ensure_valid_backup(
    session: &mut UpdateSession,
    store: &SessionStore,
) -> Result<(), UpdateError> {
    let expected = match &session.backup_sha256 {
        Some(expected) => expected.clone(),
        None => {
            // A session created from a test or restored fixture may not have
            // hashed the old EXE yet; hash it now instead of failing the update.
            if session.old_exe_sha256.is_none() {
                session.old_exe_sha256 = Some(file_sha256(&session.old_exe)?);
            }
            let expected = session.old_exe_sha256.clone().unwrap();
            // Publish the backup atomically; an interrupted partial copy is never
            // accepted as a valid recovery point.
            let _ = fs::remove_file(&session.backup_exe);
            atomic_copy_verified(&session.old_exe, &session.backup_exe, &expected)?;
            session.backup_sha256 = Some(expected);
            store.save(session)?;
            return Ok(());
        }
    };
    match verify_file_sha256(&session.backup_exe, &expected) {
        Ok(()) => Ok(()),
        Err(_) => {
            let old_expected = session.old_exe_sha256.clone().ok_or_else(|| {
                UpdateError::Helper("cannot rebuild backup without old executable SHA-256".into())
            })?;
            let _ = fs::remove_file(&session.backup_exe);
            atomic_copy_verified(&session.old_exe, &session.backup_exe, &old_expected)?;
            session.backup_sha256 = Some(old_expected);
            store.save(session)
        }
    }
}

fn atomic_copy_verified(source: &Path, target: &Path, expected: &str) -> Result<(), UpdateError> {
    let parent = target
        .parent()
        .ok_or_else(|| UpdateError::Configuration("target has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("exe"),
        uuid::Uuid::new_v4()
    ));
    let result = (|| -> Result<(), UpdateError> {
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        drop(output);
        verify_file_sha256(&temporary, expected)?;
        replace_existing_file(&temporary, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn launch_program(exe: &Path) -> Result<Child, UpdateError> {
    let mut command = Command::new(exe);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command.spawn().map_err(UpdateError::HelperLaunch)
}

/// Poll the launched process's exit code until it terminates or the health
/// timeout expires. Retained for tests and for callers that intentionally wait
/// for a short-lived child; the GUI helper uses the marker + stable window loop.
#[cfg_attr(not(test), allow(dead_code))]
fn wait_for_child(mut child: Child, timeout: Duration) -> Result<i32, UpdateError> {
    let deadline = SystemTime::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().map_err(UpdateError::HelperLaunch)? {
            return Ok(status.code().unwrap_or(1));
        }
        if SystemTime::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(UpdateError::Helper(
                "new process health check timed out".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // windows-sys 0.61 no longer exports the generic SYNCHRONIZE access right.
    const SYNCHRONIZE: u32 = 0x0010_0000;
    // SAFETY: OpenProcess returns an owned handle or null. An access-denied
    // process is treated as still running so the helper never replaces early.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return windows_sys::Win32::Foundation::GetLastError() != 87; // ERROR_INVALID_PARAMETER
        }
        let result = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        result == 258 // WAIT_TIMEOUT
    }
}

#[cfg(not(windows))]
fn process_exists(_pid: u32) -> bool {
    true
}

pub fn file_sha256(path: &Path) -> Result<String, UpdateError> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_SIZE];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn verify_file_sha256(path: &Path, expected: &str) -> Result<(), UpdateError> {
    let expected = normalize_sha256(expected)?;
    let actual = file_sha256(path)?;
    if actual == expected {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch { expected, actual })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("steamserver-updater-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[allow(dead_code)]
    struct TestDir(PathBuf);

    fn release_json() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v0.2.0",
            "name": "0.2.0",
            "body": "notes",
            "html_url": "https://example.invalid/release",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-04T00:00:00Z",
            "assets": [
                {"name":"Steamserver-Downloader-win-x64.exe","browser_download_url":"https://example.invalid/app.exe","size":3},
                {"name":"SHA256SUMS.txt","browser_download_url":"https://example.invalid/sums","size":80}
            ]
        })
    }

    #[test]
    fn repository_parse_rejects_missing_parts() {
        assert!(Repository::parse("owner/repo").is_ok());
        assert!(Repository::parse("repo").is_err());
        assert!(Repository::parse("owner/repo/extra").is_err());
        assert!(Repository::parse("/repo").is_err());
    }

    #[test]
    fn selects_windows_executable_and_parses_checksums() {
        let mut release: Release = serde_json::from_value(release_json()).unwrap();
        release.assets.push(ReleaseAsset {
            name: "Steamserver-Downloader-helper.exe".into(),
            api_url: None,
            browser_download_url: "https://example.invalid/helper.exe".into(),
            size: 999,
            digest: None,
        });
        assert_eq!(
            release.windows_exe().unwrap().name,
            "Steamserver-Downloader-win-x64.exe"
        );
        let hash = "a".repeat(64);
        assert_eq!(
            checksum_for_asset(
                &format!("{hash}  Steamserver-Downloader-win-x64.exe\n"),
                release.windows_exe().unwrap().name.as_str()
            ),
            Some(hash.clone())
        );
        assert_eq!(
            checksum_for_asset(&format!("{hash} *other.exe"), "app.exe"),
            None
        );
        assert!(normalize_sha256("abc").is_err());
        assert!(normalize_sha256(&hash).is_ok());
    }

    #[test]
    fn streaming_hash_check_success_and_failure() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = test_dir();
            let output = dir.join("app.exe");
            let expected = hex_lower(&Sha256::digest(b"abc"));
            let mut stream = futures_util::stream::iter(vec![
                Ok::<Vec<u8>, reqwest::Error>(b"a".to_vec()),
                Ok(b"bc".to_vec()),
            ]);
            let seen = std::sync::Mutex::new(Vec::new());
            let progress = |downloaded, total| {
                seen.lock().unwrap().push((downloaded, total));
            };
            stream_to_hashed_file(&mut stream, &output, &expected, 3, Some(&progress))
                .await
                .unwrap();
            assert_eq!(fs::read(&output).unwrap(), b"abc");
            assert_eq!(seen.lock().unwrap().last(), Some(&(3, 3)));
            let mut stream =
                futures_util::stream::iter(vec![Ok::<Vec<u8>, reqwest::Error>(b"abc".to_vec())]);
            assert!(matches!(
                stream_to_hashed_file(&mut stream, &output, &"0".repeat(64), 3, None).await,
                Err(UpdateError::ChecksumMismatch { .. })
            ));
        });
    }

    #[test]
    fn paused_stream_keeps_partial_bytes_and_resumes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = test_dir();
            let output = dir.join("app.exe");
            let expected = hex_lower(&Sha256::digest(b"abcde"));
            let gate = DownloadGate::new();
            let gate_for_stream = gate.clone();
            let mut pause_after_first = true;
            let mut stream = futures_util::stream::iter(vec![
                Ok::<Vec<u8>, reqwest::Error>(b"ab".to_vec()),
                Ok(b"cde".to_vec()),
            ])
            .map(move |chunk| {
                if pause_after_first {
                    pause_after_first = false;
                    gate_for_stream.pause();
                }
                chunk
            });
            let result = stream_to_hashed_file_inner(
                &mut stream,
                &output,
                &expected,
                5,
                None,
                Some(&gate),
                0,
            )
            .await;
            assert!(matches!(result, Err(UpdateError::Paused)));
            assert_eq!(fs::read(&output).unwrap(), b"ab");

            gate.resume();
            let partial = fs::metadata(&output).unwrap().len();
            let mut remaining =
                futures_util::stream::iter(vec![Ok::<Vec<u8>, reqwest::Error>(b"cde".to_vec())]);
            stream_to_hashed_file_inner(
                &mut remaining,
                &output,
                &expected,
                5,
                None,
                Some(&gate),
                partial,
            )
            .await
            .unwrap();
            assert_eq!(fs::read(&output).unwrap(), b"abcde");
        });
    }

    type RangeServer = (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<Option<String>>>>,
        std::thread::JoinHandle<()>,
    );

    fn spawn_range_server(asset_bytes: Vec<u8>, request_count: usize) -> RangeServer {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let asset_hash = hex_lower(&Sha256::digest(&asset_bytes));
        let mut release = release_json();
        release["assets"][0]["browser_download_url"] =
            serde_json::json!(format!("http://{address}/app.exe"));
        release["assets"][0]["url"] =
            serde_json::json!(format!("http://{address}/api-asset/app.exe"));
        release["assets"][0]["size"] = serde_json::json!(asset_bytes.len());
        release["assets"][1]["browser_download_url"] =
            serde_json::json!(format!("http://{address}/SHA256SUMS.txt"));
        release["assets"][1]["url"] =
            serde_json::json!(format!("http://{address}/api-asset/SHA256SUMS.txt"));
        let release_body = serde_json::to_vec(&release).unwrap();
        let checksum_body =
            format!("{asset_hash}  Steamserver-Downloader-win-x64.exe\r\n").into_bytes();
        let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ranges_for_server = ranges.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]).into_owned();
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let range = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|line| {
                        line.split_once(':')
                            .map(|(_, value)| value.trim().to_string())
                    });
                if path == "/api-asset/app.exe" {
                    ranges_for_server.lock().unwrap().push(range.clone());
                    let start = range
                        .as_deref()
                        .and_then(|value| value.strip_prefix("bytes="))
                        .and_then(|value| value.split('-').next())
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    if start > 0 && start < asset_bytes.len() {
                        let body = &asset_bytes[start..];
                        write!(
                            stream,
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            asset_bytes.len() - 1,
                            asset_bytes.len(),
                            body.len()
                        )
                        .unwrap();
                        stream.write_all(body).unwrap();
                    } else {
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            asset_bytes.len()
                        )
                        .unwrap();
                        stream.write_all(&asset_bytes).unwrap();
                    }
                } else {
                    let (content_type, body) = if path.ends_with("/releases/latest") {
                        ("application/json", release_body.clone())
                    } else if path == "/api-asset/SHA256SUMS.txt" {
                        ("text/plain", checksum_body.clone())
                    } else {
                        panic!("unexpected request path: {path}");
                    };
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .unwrap();
                    stream.write_all(&body).unwrap();
                }
            }
        });
        (address, ranges, server)
    }

    #[test]
    fn partial_download_resumes_with_an_http_range_request() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let asset_bytes: Vec<u8> = (0..200_000u32).map(|value| (value % 251) as u8).collect();
        let (address, ranges, server) = spawn_range_server(asset_bytes.clone(), 3);
        runtime.block_on(async {
            let dir = test_dir();
            let client =
                GitHubClient::with_api_base("owner/repo", &format!("http://{address}/api"))
                    .unwrap();
            let release = client.latest_release().await.unwrap();
            let partial = dir
                .join("updates")
                .join("v0.2.0")
                .join(".Steamserver-Downloader-win-x64.exe.part");
            fs::create_dir_all(partial.parent().unwrap()).unwrap();
            fs::write(&partial, &asset_bytes[..50_000]).unwrap();
            let downloaded = download_and_verify(&client, &release, &dir, None, None)
                .await
                .unwrap();
            assert_eq!(fs::read(&downloaded.path).unwrap(), asset_bytes);
            assert!(!partial.exists(), "the part file is renamed into place");
        });
        server.join().unwrap();
        assert_eq!(
            ranges.lock().unwrap().as_slice(),
            &[Some("bytes=50000-".to_string())]
        );
    }

    #[test]
    fn stale_partial_download_restarts_from_zero_once() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let asset_bytes: Vec<u8> = (0..120_000u32).map(|value| (value % 241) as u8).collect();
        let (address, ranges, server) = spawn_range_server(asset_bytes.clone(), 4);
        runtime.block_on(async {
            let dir = test_dir();
            let client =
                GitHubClient::with_api_base("owner/repo", &format!("http://{address}/api"))
                    .unwrap();
            let release = client.latest_release().await.unwrap();
            let partial = dir
                .join("updates")
                .join("v0.2.0")
                .join(".Steamserver-Downloader-win-x64.exe.part");
            fs::create_dir_all(partial.parent().unwrap()).unwrap();
            fs::write(&partial, vec![0xABu8; 50_000]).unwrap();
            let downloaded = download_and_verify(&client, &release, &dir, None, None)
                .await
                .unwrap();
            assert_eq!(fs::read(&downloaded.path).unwrap(), asset_bytes);
        });
        server.join().unwrap();
        let seen = ranges.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "one resumed attempt, then a fresh one");
        assert_eq!(seen[0].as_deref(), Some("bytes=50000-"));
        assert_eq!(seen[1], None);
    }

    #[test]
    fn local_release_api_downloads_and_verifies_asset() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let asset_bytes = b"verified release executable".to_vec();
        let served_asset_bytes = asset_bytes.clone();
        let asset_hash = hex_lower(&Sha256::digest(&asset_bytes));
        let mut release = release_json();
        release["assets"][0]["browser_download_url"] =
            serde_json::json!(format!("http://{address}/app.exe"));
        release["assets"][0]["url"] =
            serde_json::json!(format!("http://{address}/api-asset/app.exe"));
        release["assets"][0]["size"] = serde_json::json!(asset_bytes.len());
        release["assets"][1]["browser_download_url"] =
            serde_json::json!(format!("http://{address}/SHA256SUMS.txt"));
        release["assets"][1]["url"] =
            serde_json::json!(format!("http://{address}/api-asset/SHA256SUMS.txt"));
        let release_body = serde_json::to_vec(&release).unwrap();
        let checksum_body =
            format!("{asset_hash}  Steamserver-Downloader-win-x64.exe\r\n").into_bytes();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0_u8; 2048];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap();
                let (content_type, body) = if path.ends_with("/releases/latest") {
                    ("application/json", release_body.clone())
                } else if path == "/api-asset/SHA256SUMS.txt" {
                    ("text/plain", checksum_body.clone())
                } else if path == "/api-asset/app.exe" {
                    ("application/octet-stream", served_asset_bytes.clone())
                } else {
                    panic!("unexpected request path: {path}");
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = test_dir();
            let client =
                GitHubClient::with_api_base("owner/repo", &format!("http://{address}/api"))
                    .unwrap();
            let release = client.latest_release().await.unwrap();
            let downloaded = download_and_verify(&client, &release, &dir, None, None)
                .await
                .unwrap();
            assert_eq!(downloaded.release.tag_name, "v0.2.0");
            assert_eq!(downloaded.sha256, asset_hash);
            assert_eq!(fs::read(downloaded.path).unwrap(), asset_bytes);
        });
        server.join().unwrap();
    }

    fn make_test_session(dir: &Path, new_bytes: &[u8]) -> UpdateSession {
        let downloaded = DownloadedRelease {
            release: serde_json::from_value(release_json()).unwrap(),
            asset: ReleaseAsset {
                name: "app.exe".into(),
                api_url: None,
                browser_download_url: "https://example.invalid/app.exe".into(),
                size: new_bytes.len() as u64,
                digest: None,
            },
            path: dir.join("new.exe"),
            sha256: hex_lower(&Sha256::digest(new_bytes)),
            size: new_bytes.len() as u64,
        };
        UpdateSession::new(dir, &downloaded, &dir.join("old.exe")).unwrap()
    }

    #[test]
    fn session_persistence_round_trip_and_corruption() {
        let dir = test_dir();
        let store = SessionStore::new(&dir);
        let downloaded = DownloadedRelease {
            release: serde_json::from_value(release_json()).unwrap(),
            asset: ReleaseAsset {
                name: "app.exe".into(),
                api_url: None,
                browser_download_url: "https://example.invalid/app.exe".into(),
                size: 3,
                digest: None,
            },
            path: dir.join("updates/v0.2.0/app.exe"),
            sha256: "a".repeat(64),
            size: 3,
        };
        let mut session =
            UpdateSession::new(&dir, &downloaded, &dir.join("Steamserver-Downloader.exe")).unwrap();
        session.phase = UpdatePhase::WaitingForExit;
        session.touch();
        store.save(&session).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.session_id, session.session_id);
        assert_eq!(loaded.phase, UpdatePhase::WaitingForExit);
        fs::write(store.path(), b"broken").unwrap();
        assert!(store.load().is_err());
        store.clear().unwrap();
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn helper_completes_and_removes_backup_after_ready_marker() {
        let dir = test_dir();
        let mut session = make_test_session(&dir, b"new");
        fs::write(&session.new_exe, b"new").unwrap();
        fs::write(&session.old_exe, b"old").unwrap();
        session.phase = UpdatePhase::WaitingForExit;
        let store = SessionStore::new(&dir);
        store.save(&session).unwrap();
        let result = run_helper_with(
            HelperArguments {
                session_path: store.path().to_owned(),
                parent_pid: u32::MAX,
                wait_timeout: Duration::ZERO,
                health_timeout: Duration::from_secs(2),
                stable_window: Duration::ZERO,
                launch: false,
            },
            || {
                if session.ready_marker.parent().unwrap().is_dir() {
                    session.phase = UpdatePhase::HealthChecking;
                    session.mark_ready().unwrap();
                }
                false
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read(&session.old_exe).unwrap(), b"new");
        assert!(!session.backup_exe.exists());
        assert_eq!(store.load().unwrap().unwrap().phase, UpdatePhase::Completed);
    }

    #[test]
    fn helper_verification_failure_records_failed_instead_of_staying_verifying() {
        let dir = test_dir();
        let mut session = make_test_session(&dir, b"expected-new");
        fs::write(&session.new_exe, b"corrupted-new").unwrap();
        fs::write(&session.old_exe, b"old").unwrap();
        session.phase = UpdatePhase::WaitingForExit;
        let store = SessionStore::new(&dir);
        store.save(&session).unwrap();
        let result = run_helper_with(
            HelperArguments {
                session_path: store.path().to_owned(),
                parent_pid: u32::MAX,
                wait_timeout: Duration::ZERO,
                health_timeout: Duration::from_secs(1),
                stable_window: Duration::ZERO,
                launch: false,
            },
            || false,
        );
        assert!(result.is_err());
        let stored = store.load().unwrap().unwrap();
        assert_eq!(stored.phase, UpdatePhase::Failed);
        assert!(stored.failure_reason.is_some());
        assert_eq!(fs::read(&session.old_exe).unwrap(), b"old");
    }

    #[test]
    fn stale_backup_cleanup_matches_case_and_renamed_executable() {
        let dir = test_dir();
        let stale = ["steamserver-downloader.exe.abc.old", "Renamed.exe.def.OLD"];
        for name in stale {
            fs::write(dir.join(name), b"stale").unwrap();
        }
        fs::write(dir.join("unrelated.exe.abc.old"), b"keep").unwrap();
        assert_eq!(cleanup_stale_backups(&dir, "steamserver-downloader.exe"), 1);
        assert!(!dir.join(stale[0]).exists());
        assert!(dir.join(stale[1]).exists());
        assert_eq!(cleanup_stale_backups(&dir, "renamed.exe"), 1);
        assert!(!dir.join(stale[1]).exists());
        assert!(dir.join("unrelated.exe.abc.old").exists());
    }

    #[test]
    fn old_update_downloads_are_removed_but_active_asset_is_kept() {
        let dir = test_dir();
        let tag = dir.join("updates/v1.0.0");
        fs::create_dir_all(&tag).unwrap();
        let active = tag.join("active.exe");
        let old = tag.join("old.exe");
        fs::write(&active, b"active").unwrap();
        fs::write(&old, b"old").unwrap();
        assert_eq!(
            cleanup_old_update_downloads(&dir.join("updates"), Duration::ZERO, Some(&active)),
            1
        );
        assert!(active.exists());
        assert!(!old.exists());
    }

    #[test]
    fn child_exit_code_is_observed() {
        let current_exe = std::env::current_exe().unwrap();
        // Reason for the filter change: libtest's `--exact` compares against the
        // full module path, so the bare test name selected zero tests and the
        // child exited 0 — the assertion then proved nothing about exit codes.
        let status_code = wait_for_child(
            Command::new(current_exe)
                .args([
                    "updater::tests::test_exit_code_child",
                    "--exact",
                    "--nocapture",
                ])
                .env("STEAMSERVER_TEST_EXIT_CODE", "7")
                .spawn()
                .unwrap(),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(status_code, 7);
    }

    #[test]
    fn test_exit_code_child() {
        if let Ok(code) = std::env::var("STEAMSERVER_TEST_EXIT_CODE") {
            std::process::exit(code.parse().unwrap());
        }
    }

    #[test]
    fn helper_rolls_back_when_ready_marker_is_missing() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = test_dir();
            let downloaded = DownloadedRelease {
                release: serde_json::from_value(release_json()).unwrap(),
                asset: ReleaseAsset {
                    name: "app.exe".into(),
                    api_url: None,
                    browser_download_url: "https://example.invalid/app.exe".into(),
                    size: 3,
                    digest: None,
                },
                path: dir.join("new.exe"),
                sha256: hex_lower(&Sha256::digest(b"new")),
                size: 3,
            };
            fs::write(&downloaded.path, b"new").unwrap();
            let old = dir.join("old.exe");
            fs::write(&old, b"old").unwrap();
            let session_path = dir.join("updater/update-session.json");
            let mut session = UpdateSession::new(&dir, &downloaded, &old).unwrap();
            session.phase = UpdatePhase::WaitingForExit;
            let store = SessionStore::new(&dir);
            store.save(&session).unwrap();
            let args = HelperArguments {
                session_path: session_path.clone(),
                parent_pid: 999999,
                wait_timeout: Duration::ZERO,
                health_timeout: Duration::ZERO,
                stable_window: Duration::ZERO,
                launch: false,
            };
            assert!(run_helper(args).is_err());
            assert_eq!(fs::read(&old).unwrap(), b"old");
            let restored = SessionStore::new(&dir).load().unwrap().unwrap();
            assert_eq!(restored.phase, UpdatePhase::RolledBack);
        });
    }

    // Regression for the real-machine v0.1.4 failure: the helper killed the
    // unhealthy child and immediately renamed the replaced executable, which
    // was still held by the dying process. The bounded retry must absorb that
    // window so the rollback actually restores the previous build.
    #[test]
    #[cfg(windows)]
    fn rollback_retries_while_the_replaced_exe_handle_is_held() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = test_dir();
        let downloaded = DownloadedRelease {
            release: serde_json::from_value(release_json()).unwrap(),
            asset: ReleaseAsset {
                name: "app.exe".into(),
                api_url: None,
                browser_download_url: "https://example.invalid/app.exe".into(),
                size: 3,
                digest: None,
            },
            path: dir.join("new.exe"),
            sha256: hex_lower(&Sha256::digest(b"new")),
            size: 3,
        };
        fs::write(&downloaded.path, b"new").unwrap();
        let old = dir.join("old.exe");
        fs::write(&old, b"old").unwrap();
        let session_path = dir.join("updater/update-session.json");
        let mut session = UpdateSession::new(&dir, &downloaded, &old).unwrap();
        session.phase = UpdatePhase::WaitingForExit;
        let store = SessionStore::new(&dir);
        store.save(&session).unwrap();
        let session_watch = session_path.clone();
        let lock_path = old.clone();
        let lock = std::thread::spawn(move || {
            // Hold the handle only once the helper has already replaced the
            // executable: the failing rename is the rollback itself, exactly
            // like the real-machine failure.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if std::fs::read(&lock_path).is_ok_and(|bytes| bytes == b"new") {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&lock_path)
                .unwrap();
            // Release inside the bounded retry window: the first rename fails
            // against this handle, the retry after the release must succeed.
            let rollback_deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let phase = std::fs::read_to_string(&session_watch)
                    .ok()
                    .and_then(|bytes| serde_json::from_str::<serde_json::Value>(&bytes).ok())
                    .and_then(|value| {
                        value
                            .get("phase")
                            .and_then(|phase| phase.as_str().map(str::to_owned))
                    });
                if phase.as_deref() == Some("rolling_back") {
                    break;
                }
                if std::time::Instant::now() >= rollback_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(300));
            drop(file);
        });
        let args = HelperArguments {
            session_path: session_path.clone(),
            parent_pid: 999999,
            wait_timeout: Duration::ZERO,
            health_timeout: Duration::from_secs(3),
            stable_window: Duration::ZERO,
            launch: false,
        };
        assert!(run_helper(args).is_err());
        lock.join().unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"old");
        let restored = SessionStore::new(&dir).load().unwrap().unwrap();
        assert_eq!(
            restored.phase,
            UpdatePhase::RolledBack,
            "failure_reason: {:?}",
            restored.failure_reason
        );
    }

    #[test]
    fn cli_parser_handles_helper_and_mark_ready() {
        let args = [
            "helper",
            "--session",
            "data/updater/session.json",
            "--parent-pid",
            "42",
            "--wait-seconds",
            "1",
            "--health-seconds",
            "2",
            "--launch",
        ];
        let parsed = parse_cli(args).unwrap().unwrap();
        match parsed {
            HelperCommand::Run(parsed) => {
                assert_eq!(parsed.parent_pid, 42);
                assert_eq!(parsed.wait_timeout, Duration::from_secs(1));
                assert!(parsed.launch);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse_cli(["helper", "--mark-ready", "--session", "state.json"])
                .unwrap()
                .unwrap(),
            HelperCommand::MarkReady { .. }
        ));
        assert!(parse_cli(["helper"]).unwrap().is_none());
        assert!(matches!(
            parse_cli(["helper", "--help"]).unwrap().unwrap(),
            HelperCommand::Help
        ));
    }

    #[test]
    fn version_comparison_handles_prerelease() {
        let mut release: Release = serde_json::from_value(release_json()).unwrap();
        release.tag_name = "v0.2.0".into();
        assert!(release.version_is_newer("0.1.0").unwrap());
        assert!(!release.version_is_newer("0.2.0").unwrap());
        release.tag_name = "v0.2.0-beta.1".into();
        assert!(!release.version_is_newer("0.2.0").unwrap());
        assert!(release.version_is_newer("0.1.9").unwrap());
        assert!(matches!(
            release.version_is_newer("not-a-version"),
            Err(UpdateError::InvalidVersion(_))
        ));
        assert!(parse_version("1.2").is_err());
    }

    #[test]
    fn release_channel_filter_keeps_published_prereleases_for_preview() {
        let mut stable: Release = serde_json::from_value(release_json()).unwrap();
        stable.tag_name = "v1.0.0".into();
        stable.prerelease = false;
        let mut preview = stable.clone();
        preview.tag_name = "v1.1.0-beta.1".into();
        preview.prerelease = true;
        let mut draft = preview.clone();
        draft.tag_name = "v1.2.0-beta.1".into();
        draft.draft = true;
        assert_eq!(
            [preview, draft]
                .into_iter()
                .find(|release| !release.draft)
                .unwrap()
                .tag_name,
            "v1.1.0-beta.1"
        );
    }
}
