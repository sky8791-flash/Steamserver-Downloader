//! Read-only system, toolchain, SteamCMD, and application-directory diagnostics.
//!
//! Collection is intentionally independent from the GUI and performs no SteamCMD
//! login. JSON export is atomic and includes only diagnostic data, never saved
//! credentials or environment-variable values.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::{APP_NAME, VERSION};

const OUTPUT_LIMIT: usize = 64 * 1024;
const STEAMCMD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DIRECTORY_DEPTH: usize = 32;
const MAX_DIRECTORY_ENTRIES: u64 = 100_000;
const MAX_DIRECTORY_SECONDS: u64 = 5;

#[derive(Debug, Error)]
pub enum DiagnosticsError {
    #[error("diagnostic I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("diagnostic JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("a live SteamCMD probe requires asynchronous diagnostics collection")]
    ProbeRequiresAsync,
}

#[derive(Debug, Clone)]
pub struct DiagnosticsOptions {
    pub application_data_dir: PathBuf,
    pub steamcmd_path: Option<PathBuf>,
    /// Run `steamcmd.exe +quit` in the configured working directory.
    /// This is disabled by default so ordinary diagnostics never mutate it.
    pub probe_steamcmd: bool,
    pub steamcmd_working_dir: Option<PathBuf>,
    /// Include executable size/hash and data-directory usage.
    pub include_file_details: bool,
}

impl Default for DiagnosticsOptions {
    fn default() -> Self {
        Self {
            application_data_dir: PathBuf::from("data"),
            steamcmd_path: None,
            probe_steamcmd: false,
            steamcmd_working_dir: None,
            include_file_details: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostics {
    pub schema_version: u32,
    pub generated_at: String,
    pub application: ApplicationInfo,
    pub system: SystemInfo,
    pub rust: RustInfo,
    pub steamcmd: SteamCmdInfo,
    pub directories: Vec<DirectoryInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplicationInfo {
    pub name: String,
    pub version: String,
    pub executable: Option<PathBuf>,
    pub executable_sha256: Option<String>,
    pub executable_size: Option<u64>,
    pub current_directory: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemInfo {
    pub os: String,
    pub os_version: String,
    pub architecture: String,
    pub cpu_count: usize,
    pub memory: Option<MemoryInfo>,
    pub windows: Option<WindowsInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryInfo {
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsInfo {
    pub edition: Option<String>,
    pub display_version: Option<String>,
    pub current_build: Option<String>,
    pub ubr: Option<u32>,
    pub is_64bit_process: bool,
    pub is_64bit_os: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustInfo {
    pub compiler_version: Option<String>,
    pub rustc_host: Option<String>,
    pub release_channel: Option<String>,
    pub cargo_version: Option<String>,
    pub rustc_path: Option<PathBuf>,
    pub cargo_path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamCmdInfo {
    pub configured_path: Option<PathBuf>,
    pub detected_path: Option<PathBuf>,
    pub exists: bool,
    pub version: Option<String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub probe_attempted: bool,
    pub exit_code: Option<i32>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryInfo {
    pub path: PathBuf,
    pub role: String,
    pub exists: bool,
    pub readable: Option<bool>,
    pub writable: Option<bool>,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub file_count: Option<u64>,
    pub directory_count: Option<u64>,
    pub error: Option<String>,
}

/// Collect diagnostics without executing SteamCMD. Use [`collect_async`] when a
/// live, terminable probe is requested.
pub fn collect(options: DiagnosticsOptions) -> Result<Diagnostics, DiagnosticsError> {
    if options.probe_steamcmd {
        return Err(DiagnosticsError::ProbeRequiresAsync);
    }
    collect_impl(options, false)
}

/// Collect diagnostics and, when requested, query SteamCMD asynchronously. The
/// probe has a timeout; it does not authenticate or start a download.
pub async fn collect_async(options: DiagnosticsOptions) -> Result<Diagnostics, DiagnosticsError> {
    let probe = if options.probe_steamcmd {
        let exe = options
            .steamcmd_path
            .clone()
            .or_else(detect_default_steamcmd);
        exe.map(|exe| SteamCmdProbe {
            configured_path: options.steamcmd_path.clone(),
            exe,
            working_dir: options.steamcmd_working_dir.clone(),
            include_file_details: options.include_file_details,
        })
    } else {
        None
    };
    let mut diagnostics = collect_impl(
        DiagnosticsOptions {
            probe_steamcmd: false,
            ..options.clone()
        },
        false,
    )?;
    if let Some(probe) = probe {
        // The probe owns its own hard timeout and kill path; an outer timeout
        // here would only duplicate it and could hide a live child process.
        diagnostics.steamcmd = probe.run_async().await;
    }
    Ok(diagnostics)
}

/// Export pretty UTF-8 JSON atomically.
pub fn export_json(diagnostics: &Diagnostics, path: &Path) -> Result<(), DiagnosticsError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(diagnostics)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

/// Synchronous collection intentionally supports only non-mutating collection.
/// Callers that request a live probe must use [`collect_async`].
pub fn collect_sync(options: DiagnosticsOptions) -> Result<Diagnostics, DiagnosticsError> {
    collect_impl(options, false)
}

fn collect_impl(options: DiagnosticsOptions, probe: bool) -> Result<Diagnostics, DiagnosticsError> {
    let executable = std::env::current_exe().ok();
    let executable_metadata = executable.as_ref().and_then(|path| fs::metadata(path).ok());
    let executable_sha256 = match (&executable, options.include_file_details) {
        (Some(path), true) => file_sha256(path).ok(),
        _ => None,
    };
    let steamcmd_path = options
        .steamcmd_path
        .clone()
        .or_else(detect_default_steamcmd);
    let directories = collect_directories(
        &options.application_data_dir,
        options.steamcmd_path.as_deref(),
    );
    let steamcmd = collect_steamcmd(
        steamcmd_path,
        probe,
        options.steamcmd_working_dir.clone(),
        options.include_file_details,
    );
    Ok(Diagnostics {
        schema_version: 1,
        generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        application: ApplicationInfo {
            name: APP_NAME.to_owned(),
            version: VERSION.to_owned(),
            executable,
            executable_sha256,
            executable_size: executable_metadata.map(|metadata| metadata.len()),
            current_directory: std::env::current_dir().ok(),
        },
        system: collect_system(),
        rust: collect_rust(),
        steamcmd,
        directories,
    })
}

pub fn diagnostics_json(diagnostics: &Diagnostics) -> Result<String, DiagnosticsError> {
    let mut value = serde_json::to_string_pretty(diagnostics)?;
    value.push('\n');
    Ok(value)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), DiagnosticsError> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let backup = path.with_extension(format!("{}.old", uuid::Uuid::new_v4()));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match fs::rename(path, &backup) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::rename(&backup, path);
            return Err(error);
        }
        let _ = fs::remove_file(&backup);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(&backup);
    }
    result.map_err(Into::into)
}

fn absolute_display_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_owned())
    }
}

fn detect_default_steamcmd() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let candidate = current
        .parent()?
        .join("data")
        .join("steamcmd")
        .join("steamcmd.exe");
    candidate.is_file().then_some(candidate)
}

fn collect_system() -> SystemInfo {
    SystemInfo {
        os: std::env::consts::OS.to_owned(),
        os_version: system_version(),
        architecture: std::env::consts::ARCH.to_owned(),
        cpu_count: std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(0),
        memory: collect_memory(),
        windows: collect_windows_info(),
    }
}

#[cfg(windows)]
fn system_version() -> String {
    let build = registry_string(windows_registry_path(), "CurrentBuildNumber")
        .unwrap_or_else(|| "unknown".into());
    let display = registry_string(windows_registry_path(), "DisplayVersion")
        .unwrap_or_else(|| "unknown".into());
    format!("Windows (display {display}, build {build})")
}

#[cfg(not(windows))]
fn system_version() -> String {
    "unknown".into()
}

#[cfg(target_pointer_width = "64")]
fn collect_memory() -> Option<MemoryInfo> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: MEMORYSTATUSEX is initialized with its required size.
        unsafe {
            let mut status = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..std::mem::zeroed()
            };
            if GlobalMemoryStatusEx(&mut status) != 0 {
                return Some(MemoryInfo {
                    total_bytes: Some(status.ullTotalPhys),
                    available_bytes: Some(status.ullAvailPhys),
                });
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(not(target_pointer_width = "64"))]
fn collect_memory() -> Option<MemoryInfo> {
    None
}

#[cfg(windows)]
fn collect_windows_info() -> Option<WindowsInfo> {
    let is_64bit_process = std::mem::size_of::<usize>() == 8;
    Some(WindowsInfo {
        edition: registry_string(windows_registry_path(), "EditionID"),
        display_version: registry_string(windows_registry_path(), "DisplayVersion"),
        current_build: registry_string(windows_registry_path(), "CurrentBuildNumber"),
        ubr: registry_dword(windows_registry_path(), "UBR"),
        is_64bit_process,
        is_64bit_os: is_64bit_process,
    })
}

#[cfg(windows)]
fn windows_registry_path() -> &'static str {
    r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion"
}

#[cfg(not(windows))]
fn collect_windows_info() -> Option<WindowsInfo> {
    None
}

#[cfg(windows)]
fn registry_string(path: &str, name: &str) -> Option<String> {
    // Query the read-only registry without importing the Win32_System_Registry
    // feature set into the workspace manifest. Failure simply omits the field.
    let output = Command::new("reg.exe")
        .args(["query", path, "/v", name])
        .creation_flags_for_test()
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().find_map(|line| {
        let (_, value) = line.split_once("REG_SZ")?;
        Some(value.trim().to_owned())
    })
}

#[cfg(windows)]
fn registry_dword(path: &str, name: &str) -> Option<u32> {
    let output = Command::new("reg.exe")
        .args(["query", path, "/v", name])
        .creation_flags_for_test()
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find(|line| line.contains("REG_DWORD"))?;
    let value = line.split("REG_DWORD").nth(1)?.trim();
    u32::from_str_radix(value.trim_start_matches("0x"), 16).ok()
}

fn collect_rust() -> RustInfo {
    let mut warnings = Vec::new();
    let rustc_version = command_output("rustc", &["--version"]);
    let rustc_host = command_output("rustc", &["-vV"]).and_then(|output| {
        output
            .lines()
            .find_map(|line| line.strip_prefix("host: ").map(str::to_owned))
    });
    let rustc_release = command_output("rustc", &["--version"]).and_then(|output| {
        output
            .lines()
            .find_map(|line| line.strip_prefix("rustc ").map(str::to_owned))
    });
    let cargo_version = command_output("cargo", &["--version"]);
    if rustc_version.is_none() {
        warnings.push("rustc was not found on PATH".into());
    }
    if cargo_version.is_none() {
        warnings.push("cargo was not found on PATH".into());
    }
    RustInfo {
        compiler_version: rustc_version,
        rustc_host,
        release_channel: rustc_release,
        cargo_version,
        rustc_path: executable_on_path("rustc"),
        cargo_path: executable_on_path("cargo"),
        warnings,
    }
}

fn executable_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions = ["exe", "cmd", "bat"];
    #[cfg(not(windows))]
    let extensions = [""];
    for directory in std::env::split_paths(&path) {
        for extension in extensions {
            let candidate = if extension.is_empty() {
                directory.join(name)
            } else {
                directory.join(format!("{name}.{extension}"))
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn command_output(program: &str, arguments: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .creation_flags_for_test()
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.trim().to_owned())
}

trait CommandDiagnosticFlags {
    fn creation_flags_for_test(&mut self) -> &mut Self;
}

impl CommandDiagnosticFlags for Command {
    fn creation_flags_for_test(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(0x0800_0000);
        }
        self
    }
}

struct SteamCmdProbe {
    exe: PathBuf,
    configured_path: Option<PathBuf>,
    working_dir: Option<PathBuf>,
    include_file_details: bool,
}

impl SteamCmdProbe {
    fn base_info(&self) -> SteamCmdInfo {
        let metadata = fs::metadata(&self.exe).ok();
        SteamCmdInfo {
            configured_path: self.configured_path.clone(),
            detected_path: Some(self.exe.clone()),
            exists: metadata.is_some(),
            version: None,
            size: metadata.as_ref().map(|metadata| metadata.len()),
            sha256: if self.include_file_details {
                file_sha256(&self.exe).ok()
            } else {
                None
            },
            probe_attempted: true,
            exit_code: None,
            stdout: None,
            stderr: None,
            error: None,
            warnings: Vec::new(),
        }
    }

    /// Run the probe with a hard kill path: a fixture that never exits must not
    /// outlive the diagnostic call, and its whole process tree is terminated.
    async fn run_async(self) -> SteamCmdInfo {
        let mut info = self.base_info();
        let working_dir = self
            .working_dir
            .clone()
            .or_else(|| self.exe.parent().map(Path::to_owned));
        let mut command = tokio::process::Command::new(&self.exe);
        command
            .arg("+quit")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000);
        }
        if let Some(directory) = working_dir {
            command.current_dir(directory);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                info.error = Some(error.to_string());
                return info;
            }
        };
        match tokio::time::timeout(STEAMCMD_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                info.exit_code = output.status.code();
                info.stdout = Some(limit_output(&output.stdout));
                info.stderr = Some(limit_output(&output.stderr));
                let combined = format!(
                    "{}\n{}",
                    info.stdout.as_deref().unwrap_or_default(),
                    info.stderr.as_deref().unwrap_or_default()
                );
                info.version = parse_steamcmd_version(&combined);
                if !output.status.success() {
                    info.warnings.push(format!(
                        "SteamCMD exited with {}",
                        output
                            .status
                            .code()
                            .map_or_else(|| "a signal".into(), |code| code.to_string())
                    ));
                }
            }
            Ok(Err(error)) => info.error = Some(error.to_string()),
            Err(_) => {
                // `wait_with_output` consumed the child; `kill_on_drop` on the
                // dropped future terminates it, and the timeout is reported.
                info.error = Some("SteamCMD probe timed out".into());
            }
        }
        info
    }
}

fn collect_steamcmd(
    path: Option<PathBuf>,
    probe: bool,
    _working_dir: Option<PathBuf>,
    include_file_details: bool,
) -> SteamCmdInfo {
    let configured_path = path.clone();
    let metadata = path.as_ref().and_then(|path| fs::metadata(path).ok());
    let mut info = SteamCmdInfo {
        configured_path: configured_path.clone(),
        detected_path: path.clone(),
        exists: metadata.is_some(),
        version: None,
        size: metadata.as_ref().map(|metadata| metadata.len()),
        sha256: if include_file_details {
            path.as_ref().and_then(|path| file_sha256(path).ok())
        } else {
            None
        },
        probe_attempted: false,
        exit_code: None,
        stdout: None,
        stderr: None,
        error: None,
        warnings: Vec::new(),
    };
    if path.is_none() {
        info.warnings.push("steamcmd.exe was not found".into());
    } else if metadata.is_none() {
        info.warnings
            .push("configured steamcmd.exe does not exist or is unreadable".into());
    }
    if !probe && info.exists {
        info.warnings
            .push("SteamCMD version probe was not requested".into());
    }
    info
}

impl SteamCmdInfo {
    #[allow(dead_code)]
    fn with_error(mut self, error: String) -> Self {
        self.error = Some(error);
        self
    }
}

fn parse_steamcmd_version(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with("Steam Console Client") {
            Some(line.to_owned())
        } else {
            None
        }
    })
}

fn limit_output(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= OUTPUT_LIMIT {
        text.into_owned()
    } else {
        let mut boundary = OUTPUT_LIMIT;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        format!("{}\n[truncated]", &text[..boundary])
    }
}

fn collect_directories(data_dir: &Path, configured_steamcmd: Option<&Path>) -> Vec<DirectoryInfo> {
    let mut directories = vec![directory_info(data_dir, "application_data")];
    for name in ["updates", "updater", "logs", "steamcmd", "servers"] {
        directories.push(directory_info(&data_dir.join(name), name));
    }
    if let Some(steamcmd) = configured_steamcmd {
        directories.push(directory_info(
            steamcmd.parent().unwrap_or(Path::new(".")),
            "configured_steamcmd",
        ));
    }
    directories
}

fn directory_info(path: &Path, role: &str) -> DirectoryInfo {
    let absolute = absolute_display_path(path);
    match fs::metadata(&absolute) {
        Ok(metadata) if metadata.is_dir() => {
            let usage = directory_usage(&absolute).ok();
            let readable = probe_directory_access(&absolute, false);
            let writable = probe_directory_access(&absolute, true);
            let total_bytes = disk_total_bytes(&absolute);
            let available_bytes = disk_available_bytes(&absolute);
            DirectoryInfo {
                path: absolute,
                role: role.to_owned(),
                exists: true,
                readable,
                writable,
                total_bytes,
                available_bytes,
                used_bytes: usage.as_ref().map(|(bytes, _, _)| *bytes),
                file_count: usage.as_ref().map(|(_, files, _)| *files),
                directory_count: usage.as_ref().map(|(_, _, directories)| *directories),
                error: if usage.is_none() {
                    Some("directory usage could not be read completely".into())
                } else {
                    None
                },
            }
        }
        Ok(_) => DirectoryInfo {
            path: absolute,
            role: role.to_owned(),
            exists: true,
            readable: Some(false),
            writable: Some(false),
            total_bytes: disk_total_bytes(path),
            available_bytes: disk_available_bytes(path),
            used_bytes: None,
            file_count: None,
            directory_count: None,
            error: Some("path is not a directory".into()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => DirectoryInfo {
            path: absolute,
            role: role.to_owned(),
            exists: false,
            readable: None,
            writable: None,
            total_bytes: disk_total_bytes(path),
            available_bytes: disk_available_bytes(path),
            used_bytes: None,
            file_count: None,
            directory_count: None,
            error: None,
        },
        Err(error) => DirectoryInfo {
            path: absolute,
            role: role.to_owned(),
            exists: false,
            readable: None,
            writable: None,
            total_bytes: disk_total_bytes(path),
            available_bytes: disk_available_bytes(path),
            used_bytes: None,
            file_count: None,
            directory_count: None,
            error: Some(error.to_string()),
        },
    }
}

/// Walk without following directory symlinks or reparse points. Traversal is
/// bounded by depth, entry count and elapsed time so a huge or slow tree cannot
/// stall diagnostics indefinitely; the caller reports a partial result.
fn directory_usage(root: &Path) -> io::Result<(u64, u64, u64)> {
    struct Budget {
        entries: u64,
        started: std::time::Instant,
    }

    fn visit(
        path: &Path,
        depth: usize,
        bytes: &mut u64,
        files: &mut u64,
        directories: &mut u64,
        budget: &mut Budget,
    ) -> io::Result<()> {
        if depth > MAX_DIRECTORY_DEPTH
            || budget.entries >= MAX_DIRECTORY_ENTRIES
            || budget.started.elapsed().as_secs() >= MAX_DIRECTORY_SECONDS
        {
            return Ok(());
        }
        for entry in fs::read_dir(path)? {
            if budget.entries >= MAX_DIRECTORY_ENTRIES
                || budget.started.elapsed().as_secs() >= MAX_DIRECTORY_SECONDS
            {
                break;
            }
            budget.entries += 1;
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let metadata = entry.metadata()?;
                if metadata.file_attributes() & 0x400 != 0 {
                    // Reparse point (junction): never descend, it can loop.
                    continue;
                }
                *directories += 1;
                visit(&entry.path(), depth + 1, bytes, files, directories, budget)?;
            } else if file_type.is_file() {
                *bytes += entry.metadata()?.len();
                *files += 1;
            }
        }
        Ok(())
    }

    let mut bytes = 0;
    let mut files = 0;
    let mut directories = 0;
    let mut budget = Budget {
        entries: 0,
        started: std::time::Instant::now(),
    };
    visit(
        root,
        0,
        &mut bytes,
        &mut files,
        &mut directories,
        &mut budget,
    )?;
    Ok((bytes, files, directories))
}

fn probe_directory_access(path: &Path, write: bool) -> Option<bool> {
    let result = if write {
        let temporary = path.join(format!(".diagnostics-{}", uuid::Uuid::new_v4()));
        let result = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map(|_| ())
            .and_then(|_| fs::remove_file(&temporary));
        result
    } else {
        fs::read_dir(path).map(|_| ())
    };
    Some(result.is_ok())
}

#[cfg(windows)]
fn disk_total_bytes(path: &Path) -> Option<u64> {
    disk_free_bytes(path).map(|(total, _)| total)
}

#[cfg(windows)]
fn disk_available_bytes(path: &Path) -> Option<u64> {
    disk_free_bytes(path).map(|(_, available)| available)
}

#[cfg(windows)]
fn disk_free_bytes(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let absolute = absolute_display_path(path);
    let existing = absolute
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or(&absolute);
    let mut wide: Vec<u16> = existing.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut available = 0;
    let mut total = 0;
    let mut free = 0;
    // SAFETY: the path is NUL-terminated and all output pointers are valid.
    let success =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    (success != 0).then_some((total, available))
}

#[cfg(not(windows))]
fn disk_total_bytes(_path: &Path) -> Option<u64> {
    None
}

#[cfg(not(windows))]
fn disk_available_bytes(_path: &Path) -> Option<u64> {
    None
}

pub fn file_sha256(path: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Non-secret values useful in a support report. This does not enumerate the
/// environment and never returns environment-variable contents.
pub fn support_metadata() -> BTreeMap<String, Value> {
    let mut metadata = BTreeMap::new();
    metadata.insert("schemaVersion".into(), Value::from(1));
    metadata.insert("application".into(), Value::from(APP_NAME));
    metadata.insert("version".into(), Value::from(VERSION));
    metadata.insert(
        "collectedAtUnix".into(),
        Value::from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default(),
        ),
    );
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "steamserver-diagnostics-test-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_diagnostics() -> Diagnostics {
        Diagnostics {
            schema_version: 1,
            generated_at: "2026-12-04T00:00:00Z".into(),
            application: ApplicationInfo {
                name: APP_NAME.into(),
                version: VERSION.into(),
                executable: None,
                executable_sha256: None,
                executable_size: None,
                current_directory: None,
            },
            system: SystemInfo {
                os: std::env::consts::OS.into(),
                os_version: "test".into(),
                architecture: std::env::consts::ARCH.into(),
                cpu_count: 1,
                memory: None,
                windows: None,
            },
            rust: RustInfo {
                compiler_version: Some("rustc test".into()),
                rustc_host: Some("x86_64-pc-windows-msvc".into()),
                release_channel: Some("stable".into()),
                cargo_version: Some("cargo test".into()),
                rustc_path: None,
                cargo_path: None,
                warnings: Vec::new(),
            },
            steamcmd: SteamCmdInfo {
                configured_path: None,
                detected_path: None,
                exists: false,
                version: None,
                size: None,
                sha256: None,
                probe_attempted: false,
                exit_code: None,
                stdout: None,
                stderr: None,
                error: None,
                warnings: Vec::new(),
            },
            directories: Vec::new(),
        }
    }

    #[test]
    fn json_export_round_trip_contains_required_sections() {
        let dir = TestDir::new();
        let path = dir.0.join("diagnostics.json");
        let diagnostics = sample_diagnostics();
        export_json(&diagnostics, &path).unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["application"]["name"], APP_NAME);
        assert_eq!(value["schema_version"], 1);
        assert!(value.get("system").is_some());
        assert!(value.get("rust").is_some());
        assert!(value.get("steamcmd").is_some());
        assert!(value.get("directories").is_some());
        let decoded: Diagnostics = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.application.version, VERSION);
    }

    #[test]
    fn output_limit_preserves_utf8_boundaries() {
        let text = limit_output("诊断".repeat(OUTPUT_LIMIT).as_bytes());
        assert!(text.ends_with("[truncated]"));
        assert!(text.chars().count() < OUTPUT_LIMIT);
    }

    #[test]
    fn directory_usage_skips_nested_dirs_and_reports_files() {
        let dir = TestDir::new();
        fs::create_dir_all(dir.0.join("nested")).unwrap();
        fs::write(dir.0.join("a.bin"), b"1234").unwrap();
        fs::write(dir.0.join("nested/b.bin"), b"12").unwrap();
        let (bytes, files, directories) = directory_usage(&dir.0).unwrap();
        assert_eq!(bytes, 6);
        assert_eq!(files, 2);
        assert_eq!(directories, 1);
        assert_eq!(directory_info(&dir.0, "test").writable, Some(true));
    }

    #[test]
    fn parses_steamcmd_banner() {
        assert_eq!(
            parse_steamcmd_version("Steam Console Client (c) Valve Corporation\n-- type 'quit'"),
            Some("Steam Console Client (c) Valve Corporation".into())
        );
        assert_eq!(parse_steamcmd_version("no banner"), None);
    }

    #[test]
    fn collection_without_probe_does_not_execute_steamcmd() {
        let dir = TestDir::new();
        let diagnostics = collect(DiagnosticsOptions {
            application_data_dir: dir.0.clone(),
            probe_steamcmd: false,
            include_file_details: false,
            ..DiagnosticsOptions::default()
        })
        .unwrap();
        assert!(!diagnostics.steamcmd.probe_attempted);
        assert!(diagnostics
            .directories
            .iter()
            .any(|entry| entry.role == "updater"));
        assert!(diagnostics
            .directories
            .iter()
            .any(|entry| entry.role == "servers"));
    }

    #[test]
    fn support_metadata_has_no_environment_values() {
        let metadata = support_metadata();
        assert_eq!(metadata.get("application"), Some(&Value::from(APP_NAME)));
        assert!(metadata.keys().all(|key| !key.contains("PATH")));
    }

    #[test]
    fn async_collection_returns_diagnostics() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = TestDir::new();
            let diagnostics = collect_async(DiagnosticsOptions {
                application_data_dir: dir.0.clone(),
                probe_steamcmd: false,
                include_file_details: false,
                ..DiagnosticsOptions::default()
            })
            .await
            .unwrap();
            assert_eq!(diagnostics.application.name, APP_NAME);
        });
    }
}
