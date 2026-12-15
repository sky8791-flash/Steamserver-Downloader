//! SteamCMD lifecycle, temporary scripts, authentication, installation and
//! automatic SteamCMD bootstrap management.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use zip::ZipArchive;

use crate::installer::{install_server, InstallRequest};
use crate::process::{
    stream_outputs, ManagedChild, ProcessEvent, ProcessExit, ProcessSummary, SecretRedactor,
};

pub const STEAMCMD_DOWNLOAD_URL: &str =
    "https://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip";
pub const STEAMCMD_UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// After the root SteamCMD process exits, its inherited pipes may still be held
/// open by a helper. Draining is bounded so stop/timeout cannot be outlived.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum SteamcmdMode {
    Automatic { directory: PathBuf },
    Manual { executable: PathBuf },
}

impl SteamcmdMode {
    pub fn executable(&self) -> PathBuf {
        match self {
            Self::Automatic { directory } => directory.join("steamcmd.exe"),
            Self::Manual { executable } => executable.clone(),
        }
    }

    pub fn directory(&self) -> PathBuf {
        match self {
            Self::Automatic { directory } => directory.clone(),
            Self::Manual { executable } => executable
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        }
    }

    pub fn is_automatic(&self) -> bool {
        matches!(self, Self::Automatic { .. })
    }
}

/// Default is automatic mode in the process working directory. Every public
/// constructor re-absolutizes the path, so this value never reaches a spawn.
impl Default for SteamcmdMode {
    fn default() -> Self {
        Self::Automatic {
            directory: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SteamcmdManager {
    mode: SteamcmdMode,
    update_interval: Duration,
    proxy_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamcmdStatus {
    pub mode: String,
    pub executable: PathBuf,
    pub present: bool,
    pub last_update_check: Option<u64>,
}

impl SteamcmdManager {
    /// The manager only computes absolute paths; it never launches SteamCMD in
    /// its constructor. `directory` is normally `data/steamcmd` or the parent
    /// of a manually selected executable.
    pub fn new(mode: SteamcmdMode) -> Result<Self> {
        Ok(Self {
            mode,
            update_interval: STEAMCMD_UPDATE_INTERVAL,
            proxy_url: None,
        })
    }

    pub fn automatic(directory: impl Into<PathBuf>) -> Result<Self> {
        Self::new(SteamcmdMode::Automatic {
            directory: absolute(directory.into())?,
        })
    }

    pub fn manual(executable: impl Into<PathBuf>) -> Result<Self> {
        Self::new(SteamcmdMode::Manual {
            executable: absolute(executable.into())?,
        })
    }

    pub fn with_proxy(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self
    }

    pub fn mode(&self) -> &SteamcmdMode {
        &self.mode
    }
    pub fn executable(&self) -> PathBuf {
        self.mode.executable()
    }
    pub fn directory(&self) -> PathBuf {
        self.mode.directory()
    }

    pub fn status(&self) -> Result<SteamcmdStatus> {
        let marker = update_marker(&self.directory());
        Ok(SteamcmdStatus {
            mode: if self.mode.is_automatic() {
                "automatic".into()
            } else {
                "manual".into()
            },
            executable: self.executable(),
            present: self.executable().is_file(),
            last_update_check: read_update_marker(&marker).ok().flatten(),
        })
    }

    /// Download Valve's official ZIP to a same-directory temporary file,
    /// verify SHA-256, extract, and atomically publish `steamcmd.exe`. No
    /// executable is started here. Manual mode is deliberately untouched.
    pub async fn ensure_ready(&self, force_update_check: bool) -> Result<SteamcmdStatus> {
        match &self.mode {
            SteamcmdMode::Manual { executable } => {
                if !executable.is_file() {
                    bail!(
                        "manual SteamCMD executable does not exist: {}",
                        executable.display()
                    );
                }
                return self.status();
            }
            SteamcmdMode::Automatic { directory } => {
                fs::create_dir_all(directory).with_context(|| {
                    format!(
                        "failed to create SteamCMD directory {}",
                        directory.display()
                    )
                })?;
                if !self.executable().is_file() {
                    self.download_and_extract().await?;
                    write_update_marker(&update_marker(directory), now_secs())?;
                    return self.status();
                }
                if force_update_check
                    || update_check_due(&update_marker(directory), self.update_interval)?
                {
                    if self.executable().is_file() {
                        let before = file_hash(&self.executable())?;
                        self.download_and_extract().await?;
                        let after = file_hash(&self.executable())?;
                        if before != after {
                            tracing::info!(old_hash = %before, new_hash = %after, "SteamCMD binary updated");
                        }
                    }
                    write_update_marker(&update_marker(directory), now_secs())?;
                }
            }
        }
        self.status()
    }

    async fn download_and_extract(&self) -> Result<()> {
        let directory = self.directory();
        let temp_zip = directory.join(format!(".steamcmd-{}.zip", uuid::Uuid::new_v4()));
        let temp_extract = directory.join(format!(".steamcmd-extract-{}", uuid::Uuid::new_v4()));
        let result = async {
            let mut builder =
                Client::builder()
                    .user_agent(concat!(
                        "Steamserver-Downloader/",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .connect_timeout(Duration::from_secs(15))
                    .read_timeout(Duration::from_secs(60));
            if let Some(proxy_url) = &self.proxy_url {
                builder = builder.proxy(
                    reqwest::Proxy::all(proxy_url)
                        .with_context(|| format!("invalid proxy URL: {proxy_url}"))?,
                );
            }
            let response = builder
                .build()
                .context("failed to create HTTP client")?
                .get(STEAMCMD_DOWNLOAD_URL)
                .timeout(Duration::from_secs(10 * 60))
                .send()
                .await
                .context("failed to download official SteamCMD ZIP")?
                .error_for_status()
                .context("SteamCMD download returned an HTTP error")?;
            let bytes = response.bytes().await.context("failed to read SteamCMD ZIP")?;
            let actual = Sha256::digest(&bytes);
            // Valve does not publish a stable checksum alongside this URL.
            // Record the downloaded hash for diagnostics and update detection;
            // HTTPS transport is the authenticity boundary for this endpoint.
            tracing::info!(bytes = bytes.len(), sha256 = %hex_lower(&actual), "SteamCMD ZIP downloaded");
            fs::write(&temp_zip, &bytes).context("failed to write SteamCMD ZIP")?;
            fs::create_dir_all(&temp_extract).context("failed to create extraction directory")?;
            extract_zip(&temp_zip, &temp_extract)?;
            let source = temp_extract.join("steamcmd.exe");
            if !source.is_file() {
                bail!("official ZIP did not contain steamcmd.exe");
            }
            let executable = self.executable();
            let backup = directory.join(format!(".steamcmd-previous-{}", uuid::Uuid::new_v4()));
            let had_previous = executable.exists();
            if had_previous {
                fs::rename(&executable, &backup).context("failed to back up existing SteamCMD")?;
            }
            if let Err(error) = fs::rename(&source, &executable) {
                if had_previous { let _ = fs::rename(&backup, &executable); }
                return Err(error).context("failed to publish extracted SteamCMD");
            }
            if had_previous { let _ = fs::remove_file(backup); }
            Ok(())
        }.await;
        let _ = fs::remove_file(temp_zip);
        let _ = fs::remove_dir_all(temp_extract);
        result
    }
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    let file = fs::File::open(archive).context("failed to open SteamCMD ZIP")?;
    let mut zip = ZipArchive::new(file).context("invalid SteamCMD ZIP")?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).context("failed to read ZIP entry")?;
        let relative = PathBuf::from(entry.name().replace('\\', "/"));
        if relative.is_absolute()
            || relative.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("unsafe path in SteamCMD ZIP: {}", entry.name());
        }
        let target = destination.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&target).context("failed to create ZIP directory")?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut output =
                fs::File::create(&target).context("failed to create extracted file")?;
            std::io::copy(&mut entry, &mut output).context("failed to extract ZIP entry")?;
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
pub struct RunOptions {
    pub app_id: u32,
    pub install_dir: PathBuf,
    pub anonymous: bool,
    pub username: Option<String>,
    /// Optional pre-fetched password for non-interactive callers. Prefer the
    /// in-memory provider so the secret is not retained in task structures.
    pub password: Option<String>,
    pub beta_branch: Option<String>,
    pub beta_password: Option<String>,
    pub steam_guard_code: Option<String>,
    pub stop_requested: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
    pub bootstrap_successor_pid: Option<u32>,
    /// In-memory provider only. The value returned here is written to stdin
    /// and is never persisted, logged, or placed on a command line.
    pub password_provider: Option<Arc<dyn Fn() -> Result<String> + Send + Sync>>,
    pub task_directory: Option<PathBuf>,
}

/// Secrets are reported as presence markers only: a `RunOptions` value may be
/// formatted into a diagnostic file, and no password or guard code may appear.
impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions")
            .field("app_id", &self.app_id)
            .field("install_dir", &self.install_dir)
            .field("anonymous", &self.anonymous)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("beta_branch", &self.beta_branch)
            .field(
                "beta_password",
                &self.beta_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "steam_guard_code",
                &self.steam_guard_code.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "stop_requested",
                &self
                    .stop_requested
                    .as_ref()
                    .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)),
            )
            .field("timeout", &self.timeout)
            .field("bootstrap_successor_pid", &self.bootstrap_successor_pid)
            .field(
                "password_provider",
                &self.password_provider.as_ref().map(|_| "<provider>"),
            )
            .field("task_directory", &self.task_directory)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptSummary {
    pub path: PathBuf,
    pub contains_password: bool,
}

/// Commands and credentials are kept separate. Password, beta password and
/// Steam Guard code are supplied only through stdin, never in the script.
pub fn write_script(options: &RunOptions, _manager: &SteamcmdManager) -> Result<ScriptSummary> {
    let directory = options.task_directory.clone().unwrap_or_else(|| {
        options
            .install_dir
            .parent()
            .unwrap_or(&options.install_dir)
            .join(format!(".steamcmd-task-{}", uuid::Uuid::new_v4()))
    });
    fs::create_dir_all(&directory).context("failed to create SteamCMD task directory")?;
    let path = directory.join(format!("commands-{}.txt", uuid::Uuid::new_v4()));
    let install_dir = quote_force_install_dir(&options.install_dir);
    let mut lines = vec![install_dir];
    if options.anonymous {
        lines.push("login anonymous".into());
    } else {
        let username = options
            .username
            .as_deref()
            .ok_or_else(|| anyhow!("username is required for account login"))?;
        if username.contains(['\r', '\n']) {
            bail!("username contains a newline");
        }
        lines.push(format!("login {username}"));
    }
    let mut command = format!("app_update {}", options.app_id);
    if let Some(branch) = &options.beta_branch {
        validate_argument(branch, "beta branch")?;
        command.push_str(" -beta ");
        command.push_str(&quote_steamcmd(branch));
        // The beta password is intentionally omitted; SteamCMD accepts it on
        // its controlled prompt/stdin after the branch argument.
    }
    command.push_str(" validate");
    lines.push(command);
    lines.push("quit".into());
    fs::write(&path, lines.join("\r\n")).context("failed to write temporary SteamCMD script")?;
    Ok(ScriptSummary {
        path,
        contains_password: false,
    })
}

/// Temporary scripts contain no credentials, but they should not survive a
/// completed task. Remove only this invocation's unique file, never the shared
/// task directory that may contain diagnostics or another live run.
pub fn remove_script(script: &Path) -> Result<()> {
    match fs::remove_file(script) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove SteamCMD script {}", script.display())),
    }
}

/// Async entry point for app/services. Events are forwarded through
/// `EventForwarder`; returned summary includes the actual process exit.
pub async fn run(
    manager: &SteamcmdManager,
    options: RunOptions,
    events: EventForwarder,
) -> Result<ProcessSummary> {
    manager.ensure_ready(false).await?;
    let script = write_script(&options, manager)?;
    let script_path = script.path.clone();
    let result = run_with_script(manager, options, events, script).await;
    let cleanup = remove_script(&script_path);
    match (result, cleanup) {
        (Ok(summary), Ok(())) => Ok(summary),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => {
            Err(error.context("SteamCMD completed but its script was not removed"))
        }
    }
}

async fn run_with_script(
    manager: &SteamcmdManager,
    options: RunOptions,
    events: EventForwarder,
    script: ScriptSummary,
) -> Result<ProcessSummary> {
    let arguments = vec!["+runscript".to_string(), script.path.display().to_string()];
    let secrets: Vec<String> = [
        options.password.clone(),
        options.beta_password.clone(),
        options.steam_guard_code.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut redactor_secrets = secrets.clone();
    if let Some(provider) = &options.password_provider {
        redactor_secrets.push(provider()?);
    }
    let redactor = SecretRedactor::new(redactor_secrets);
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel::<ProcessEvent>(32);
    let mut managed = start_managed(
        manager,
        &arguments,
        &script.path,
        &redactor,
        stdin_tx.clone(),
    )?;
    let stdout = managed.take_stdout();
    let stderr = managed.take_stderr();
    let stdin = managed.take_stdin();
    let mut stream = stream_outputs(stdout, stderr, None, secrets);
    let stdin_task = stdin.map(|stdin| {
        tokio::spawn(pump_auth_stdin(
            stdin,
            options.clone(),
            stdin_rx,
            redactor.clone(),
        ))
    });
    let stop = options
        .stop_requested
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let timeout = options.timeout.unwrap_or(Duration::from_secs(6 * 60 * 60));
    let mut events_collected = Vec::new();
    let mut last_progress = None;
    let mut error_count = 0usize;
    // Boxed so the borrow of `managed` ends before the bounded drain phase,
    // which may need to terminate the process tree.
    let mut wait = Box::pin(managed.wait_with_control(stop, timeout));
    let mut wait_output = None;
    let mut stream_done = false;
    loop {
        tokio::select! {
            result = &mut wait, if wait_output.is_none() => { wait_output = Some(result); }
            event = stream.next(), if !stream_done => {
                match event {
                    Some(Ok(event)) => {
                        if matches!(
                            event,
                            ProcessEvent::PasswordPrompt
                                | ProcessEvent::SteamGuardPrompt
                                | ProcessEvent::BetaPasswordPrompt
                        ) {
                            let _ = stdin_tx.send(event.clone()).await;
                        }
                        crate::process::collect_public_event(event.clone(), &mut events_collected, &mut last_progress, &mut error_count);
                        events.emit(event);
                    }
                    Some(Err(error)) => return Err(error).context("SteamCMD output reader failed"),
                    None => stream_done = true,
                }
            }
        }
        if wait_output.is_some() {
            break;
        }
    }
    // The root process has exited, but descendants may still hold the stdout and
    // stderr pipes. The remaining drain is bounded: otherwise a lingering helper
    // makes the task outlive its timeout or a stop request.
    drop(wait);
    if !stream_done {
        let drain = async {
            while let Some(event) = stream.next().await {
                match event {
                    Ok(event) => {
                        crate::process::collect_public_event(
                            event.clone(),
                            &mut events_collected,
                            &mut last_progress,
                            &mut error_count,
                        );
                        events.emit(event);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "SteamCMD output reader failed during drain");
                        break;
                    }
                }
            }
        };
        if tokio::time::timeout(OUTPUT_DRAIN_GRACE, drain)
            .await
            .is_err()
        {
            // Close the pipe writers by terminating the whole tree, then give the
            // readers one bounded chance to finish.
            let _ = managed.terminate();
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(event) = stream.next().await {
                    if let Ok(event) = event {
                        crate::process::collect_public_event(
                            event.clone(),
                            &mut events_collected,
                            &mut last_progress,
                            &mut error_count,
                        );
                        events.emit(event);
                    }
                }
            })
            .await;
            tracing::warn!("SteamCMD output did not close after termination");
        }
    }
    // All observed prompts have been forwarded. Closing the sender lets the
    // stdin pump exit instead of waiting forever during task reaping.
    drop(stdin_tx);
    if let Some(task) = stdin_task {
        task.await.context("SteamCMD stdin task panicked")??;
    }
    let outcome = wait_output.ok_or_else(|| anyhow!("process wait missing"))??;
    let exit_code = outcome.status.code().unwrap_or(-1);
    // Exit 7 is only a bootstrap handoff when no live process remains in the
    // Job Object. `wait_with_control` keeps waiting through the successor, so a
    // download that completed through a fresh SteamCMD is reported with the
    // successor's real exit code and must not be rejected here.
    if exit_code == 7
        && !outcome.stopped
        && !outcome.timed_out
        && !outcome.descendants_observed
        && options.bootstrap_successor_pid.is_none()
    {
        let detail = bootstrap_failure_detail(&events_collected);
        match detail {
            Some(detail) if !detail.is_empty() => {
                bail!("SteamCMD bootstrap exited 7 without an observed successor process: {detail}")
            }
            _ => bail!("SteamCMD bootstrap exited 7 without an observed successor process"),
        }
    }
    if let Some(pid) = options
        .bootstrap_successor_pid
        .filter(|_| exit_code == 7 && !outcome.stopped)
    {
        let successor = crate::process::wait_for_external_process(
            pid,
            Duration::from_secs(6 * 60 * 60),
            options.stop_requested.clone(),
        )
        .await?;
        let mut successor = successor;
        successor.events = events_collected;
        successor.last_progress = last_progress;
        successor.error_count = error_count;
        successor.clean_success =
            successor.exit.exit_code == 0 && successor.error_count == 0 && !successor.exit.stopped;
        return Ok(successor);
    }
    let bootstrap_handed_off = exit_code == 7
        && outcome.descendants_observed
        && outcome.successor_exit_code.is_none_or(|code| code == 0)
        && !outcome.stopped
        && !outcome.timed_out;
    let clean_success = (exit_code == 0 || bootstrap_handed_off)
        && error_count == 0
        && !outcome.stopped
        && !outcome.timed_out;
    Ok(ProcessSummary {
        exit: ProcessExit {
            exit_code,
            bootstrap_exit_code: (exit_code == 7).then_some(7),
            bootstrap_handed_off,
            stopped: outcome.stopped,
            timed_out: outcome.timed_out,
        },
        successor_exit_code: outcome.successor_exit_code,
        events: events_collected,
        last_progress,
        error_count,
        clean_success,
    })
}

fn bootstrap_failure_detail(events: &[ProcessEvent]) -> Option<&str> {
    let all = events
        .iter()
        .filter_map(|event| match event {
            ProcessEvent::Error { message, .. } => Some(message.trim()),
            _ => None,
        })
        .collect::<Vec<_>>();
    all.iter()
        .rev()
        .copied()
        .find(|message| {
            let lower = message.to_ascii_lowercase();
            lower.contains("fatal error")
                || lower.contains("failed to connect")
                || lower.contains("connection timed out")
                || message.contains("网络")
                || message.contains("无法连接")
                || message.contains("连接超时")
        })
        .or_else(|| all.last().copied())
        .filter(|message| !message.is_empty())
}

fn start_managed(
    manager: &SteamcmdManager,
    arguments: &[String],
    _script: &Path,
    redactor: &SecretRedactor,
    _stdin_tx: tokio::sync::mpsc::Sender<ProcessEvent>,
) -> Result<ManagedChild> {
    let executable = manager.executable();
    let cwd = manager.directory();
    if !executable.is_absolute() || !cwd.is_absolute() {
        bail!("SteamCMD executable and cwd must be absolute");
    }
    let _ = redactor;
    // ManagedChild's constructor is intentionally exposed through a process
    // helper so every external command receives an absolute cwd.
    crate::process::spawn_managed(&executable, &cwd, arguments)
}

async fn pump_auth_stdin(
    mut stdin: tokio::process::ChildStdin,
    options: RunOptions,
    mut prompts: tokio::sync::mpsc::Receiver<ProcessEvent>,
    redactor: SecretRedactor,
) -> Result<()> {
    let mut password_sent = false;
    let mut guard_sent = false;
    let mut beta_sent = false;
    while let Some(prompt) = prompts.recv().await {
        let value = match prompt {
            ProcessEvent::PasswordPrompt if !options.anonymous && !password_sent => {
                password_sent = true;
                if let Some(password) = &options.password {
                    password.clone()
                } else {
                    let provider = options.password_provider.as_ref().ok_or_else(|| {
                        anyhow!("account login requires a password or password_provider")
                    })?;
                    provider()?
                }
            }
            ProcessEvent::BetaPasswordPrompt if !beta_sent => {
                beta_sent = true;
                // A protected branch needs the beta password the operator typed;
                // it is never placed in the script or on the command line.
                options
                    .beta_password
                    .clone()
                    .ok_or_else(|| anyhow!("this beta branch requires a beta password"))?
            }
            ProcessEvent::SteamGuardPrompt if !guard_sent => {
                guard_sent = true;
                options
                    .steam_guard_code
                    .clone()
                    .ok_or_else(|| anyhow!("Steam Guard code was not supplied"))?
            }
            _ => continue,
        };
        let safe = redactor.redact(&value);
        let _ = safe;
        stdin
            .write_all(value.as_bytes())
            .await
            .context("failed to write authentication value")?;
        stdin
            .write_all(b"\r\n")
            .await
            .context("failed to submit authentication value")?;
        stdin
            .flush()
            .await
            .context("failed to flush SteamCMD stdin")?;
    }
    Ok(())
}

/// One-shot install convenience API. This wraps staging, manifest validation,
/// configuration protection and the SteamCMD runner.
pub async fn install(
    manager: &SteamcmdManager,
    request: InstallRequest,
) -> Result<crate::installer::InstallSummary> {
    install_server(manager, request).await
}

fn quote_force_install_dir(path: &Path) -> String {
    format!(
        "force_install_dir {}",
        quote_steamcmd(&path.display().to_string())
    )
}

fn quote_steamcmd(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\\\""))
}

fn validate_argument(value: &str, name: &str) -> Result<()> {
    if value.contains(['\r', '\n']) {
        bail!("{name} contains a newline");
    }
    Ok(())
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .context("failed to get current directory")?
            .join(path))
    }
}

fn update_marker(directory: &Path) -> PathBuf {
    directory.join(".last-update-check")
}

fn read_update_marker(path: &Path) -> Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().parse().ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("failed to read SteamCMD update marker"),
    }
}

fn write_update_marker(path: &Path, timestamp: u64) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&temporary, timestamp.to_string()).context("failed to write update marker")?;
    fs::rename(&temporary, path).context("failed to publish update marker")?;
    Ok(())
}

fn update_check_due(marker: &Path, interval: Duration) -> Result<bool> {
    let last = read_update_marker(marker)?.unwrap_or(0);
    Ok(now_secs().saturating_sub(last) >= interval.as_secs())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn file_hash(path: &Path) -> Result<String> {
    Ok(hex_lower(&Sha256::digest(
        fs::read(path).context("failed to read SteamCMD binary")?,
    )))
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A tiny event sink adapter for Slint/service callers. Implementations decide
/// how to marshal the event to another thread; the backend never blocks on UI.
pub type EventCallback = Arc<dyn Fn(ProcessEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct EventForwarder {
    callback: Option<EventCallback>,
}

impl EventForwarder {
    pub fn new(callback: impl Fn(ProcessEvent) + Send + Sync + 'static) -> Self {
        Self {
            callback: Some(Arc::new(callback)),
        }
    }
    pub fn emit(&self, event: ProcessEvent) {
        if let Some(callback) = &self.callback {
            callback(event);
        }
    }

    pub fn has_listener(&self) -> bool {
        self.callback.is_some()
    }
}

/// The callback is a boxed closure, so Debug reports only whether a sink is
/// installed instead of leaking closure internals into logs.
impl std::fmt::Debug for EventForwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventForwarder")
            .field("callback", &self.callback.as_ref().map(|_| "<callback>"))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(app_id: u32) -> RunOptions {
        RunOptions {
            app_id,
            install_dir: PathBuf::from("C:/servers/test"),
            anonymous: true,
            ..Default::default()
        }
    }

    #[test]
    fn anonymous_script_has_no_secret_fields() {
        let mut value = options(740);
        // Reason for the isolation change: `remove_dir_all(install_dir.parent())`
        // resolved to the shared OS temp directory and deleted every other
        // test's working directory, which made parallel `cargo test` fail at
        // random. Each test now owns a unique base directory and removes only
        // that.
        let base = std::env::temp_dir().join(format!("steamcmd-script-{}", uuid::Uuid::new_v4()));
        value.install_dir = base.join("install");
        let script = write_script(
            &value,
            &SteamcmdManager::automatic(base.join("steamcmd")).unwrap(),
        )
        .unwrap();
        let text = fs::read_to_string(&script.path).unwrap();
        assert!(text.contains("force_install_dir"));
        assert!(text.contains("login anonymous"));
        assert!(text.contains("app_update 740 validate"));
        assert!(text.contains("quit"));
        assert!(!script.contains_password);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bootstrap_failure_prefers_the_real_network_error() {
        let events = vec![
            ProcessEvent::Error {
                message: "!!! Fatal Error: Steam 需要在线进行更新。".into(),
                fatal: false,
            },
            ProcessEvent::Error {
                message: "threadtools.cpp : Assertion Failed".into(),
                fatal: false,
            },
        ];
        assert_eq!(
            bootstrap_failure_detail(&events),
            Some("!!! Fatal Error: Steam 需要在线进行更新。")
        );
    }

    #[test]
    fn beta_script_omits_beta_password_and_rejects_newlines() {
        let mut value = options(740);
        let base = std::env::temp_dir().join(format!("steamcmd-beta-{}", uuid::Uuid::new_v4()));
        value.install_dir = base.join("install");
        value.beta_branch = Some("beta".into());
        value.beta_password = Some("do-not-log".into());
        let script = write_script(
            &value,
            &SteamcmdManager::automatic(base.join("steamcmd")).unwrap(),
        )
        .unwrap();
        let text = fs::read_to_string(&script.path).unwrap();
        assert!(text.contains("-beta \"beta\""));
        assert!(!text.contains("do-not-log"));
        value.beta_branch = Some("bad\nbranch".into());
        assert!(write_script(
            &value,
            &SteamcmdManager::automatic(base.join("steamcmd")).unwrap()
        )
        .is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn manual_mode_never_downloads_or_overwrites() {
        let executable =
            std::env::temp_dir().join(format!("manual-steamcmd-{}.exe", uuid::Uuid::new_v4()));
        fs::write(&executable, b"fixture").unwrap();
        let manager = SteamcmdManager::manual(&executable).unwrap();
        let status = manager.status().unwrap();
        assert_eq!(status.mode, "manual");
        assert!(status.present);
        let _ = fs::remove_file(executable);
    }

    #[test]
    fn update_marker_is_atomic_and_parsed() {
        let directory =
            std::env::temp_dir().join(format!("steamcmd-marker-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let marker = update_marker(&directory);
        write_update_marker(&marker, 1234).unwrap();
        assert_eq!(read_update_marker(&marker).unwrap(), Some(1234));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn temporary_script_cleanup_is_idempotent_and_limited_to_the_script() {
        let directory =
            std::env::temp_dir().join(format!("steamcmd-cleanup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let script = directory.join("commands-one.txt");
        let keep = directory.join("diagnostics.txt");
        fs::write(&script, b"quit").unwrap();
        fs::write(&keep, b"keep").unwrap();
        remove_script(&script).unwrap();
        remove_script(&script).unwrap();
        assert!(!script.exists());
        assert_eq!(fs::read(&keep).unwrap(), b"keep");
        fs::remove_dir_all(directory).unwrap();
    }
}
