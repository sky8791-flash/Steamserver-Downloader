//! Application assembly and the Slint/backend event bridge.
//!
//! UI callbacks submit commands and immediately update only their own weak
//! window. A command worker owns the queue; Tokio workers perform blocking-free
//! SteamCMD/installer work and report structured events back to the UI thread.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::runtime::Runtime;

use crate::catalog::{
    Catalog, CatalogEntry, CatalogError, CatalogSource, LoginHint, SourceError, SourceErrorKind,
    RECOMMENDED_SOURCE_URL,
};
use crate::catalog_source::{ManifestClient, ManifestOutcome};
use crate::config::{
    load_settings, save_settings, validate_proxy_url, DataPaths, Settings, SteamCmdSource, Theme,
    UpdateChannel,
};
use crate::credentials::{CredentialSaveMode, CredentialStore, Credentials};
use crate::diagnostics::{self, DiagnosticsOptions};
use crate::i18n::{I18n, Language};
use crate::installer::{InstallPhase, RecoveryAction, RecoveryState};
use crate::logging::{cleanup_old_logs, redact, TaskLogWriter, TASK_LOG_RETENTION};
use crate::shell;
use crate::steamapi::AppInfo;
use crate::steamcmd::SteamcmdManager;
use crate::tasks::{now_seconds, Task, TaskKind, TaskOptions, TaskProgress, TaskQueue, TaskStatus};
use crate::tray::{TrayEvent, TrayLabels, TrayRuntime};
use crate::updater::{GitHubClient, REPOSITORY};
use crate::{APP_NAME, VERSION};

slint::include_modules!();

#[path = "app_worker.rs"]
mod worker;

use worker::{run_one, PendingSecrets, WorkerJob};

const UI_LOG_LINES: usize = 500;

#[derive(Clone)]
enum Command {
    Start {
        id: String,
        app_id: u32,
        name: String,
        install_dir: PathBuf,
        kind: TaskKind,
        options: Box<TaskOptions>,
        password: String,
        beta_password: String,
        guard_code: String,
    },
    Stop,
    ConfirmSteamConflict,
    CancelSteamConflict,
    /// Pause the queue and install the staged update after the active task ends.
    /// `stop` additionally asks that task to exit immediately.
    PrepareUpdate {
        stop: bool,
    },
    Remove(String),
    Retry(String),
    Recover {
        id: String,
        action: RecoveryAction,
    },
    ToggleQueue,
    InstallSteamcmd,
    /// Look up public build ids for the catalog. `force` ignores the cache TTL.
    RefreshVersions {
        force: bool,
    },
    ClearCatalogCache,
    AddCatalogSource {
        url: String,
        name: String,
    },
    RefreshCatalogSource {
        id: String,
    },
    RefreshAllCatalogSources,
    RemoveCatalogSource {
        id: String,
    },
    SetCatalogSourceEnabled {
        id: String,
        enabled: bool,
    },
    TestProxy,
    ExportDiagnostics,
    /// `download` also fetches and verifies the release asset, preparing the
    /// update session the helper needs; a bare check only reports the version.
    CheckUpdates {
        download: bool,
    },
    /// Stop the running update download between chunks; the partial file stays
    /// on disk so `CheckUpdates { download: true }` resumes it.
    PauseUpdateDownload,
    PersistSettings,
    Quit,
}

#[derive(Debug, Clone)]
enum BackendEvent {
    Line {
        id: String,
        text: String,
    },
    Stage {
        id: String,
        status: TaskStatus,
    },
    Progress {
        id: String,
        progress: TaskProgress,
    },
    Finished {
        id: String,
        status: TaskStatus,
        error: Option<String>,
        /// SteamCMD refused the App for the anonymous login. Translated on the
        /// UI thread, which owns the i18n table.
        anonymous_rejected: bool,
    },
    Notice {
        message: String,
        error: bool,
    },
    /// A recovery action finished and must be acknowledged in a dialog.
    RecoveryFinished {
        title: String,
        message: String,
    },
    /// One successful public-build lookup.
    VersionInfo(AppInfo),
    /// The version sweep finished; counts feed the notice line.
    VersionsFinished {
        fetched: usize,
        failed: usize,
    },
    /// One catalog source finished its fetch attempt.
    CatalogSourceUpdated {
        id: String,
        outcome: std::result::Result<SourceUpdate, SourceError>,
    },
    /// A version check is running.
    UpdateChecking,
    /// A newer release was found and the download option may be offered.
    UpdateAvailable {
        version: String,
    },
    /// The channel has nothing newer than the running build.
    UpToDate {
        version: String,
    },
    /// The verified download started streaming the asset.
    UpdateDownloading,
    /// The asset finished streaming and its checksum is being verified.
    UpdateVerifying,
    UpdateProgress {
        downloaded: u64,
        total: Option<u64>,
    },
    /// The operator paused the download; `downloaded` is what stays on disk.
    UpdatePaused {
        downloaded: u64,
        total: Option<u64>,
    },
    /// A background update check failed; this is informational and must not turn
    /// the task status bar into an error.
    UpdateCheckFailed(String),
    /// The proxy test finished; the result is shown in its own dialog.
    ProxyTested {
        message: String,
    },
    /// A verified update asset is on disk; the helper must replace the EXE after
    /// this process exits.
    UpdateReady {
        version: String,
        path: PathBuf,
        session_path: PathBuf,
    },
    /// A prepared update should start its helper once the queue has no active task.
    UpdateInstallReady,
    /// The download-and-verify pass ended, successfully or not, so the button
    /// accepts a new request again.
    UpdateCheckSettled,
    /// An account task is waiting for the operator to acknowledge that the
    /// desktop Steam client may be signed out by SteamCMD.
    SteamConflict,
}

/// Result of one version check or download pass, produced off the UI thread.
enum UpdateOutcome {
    UpToDate(String),
    Available(String),
    Ready {
        version: String,
        path: PathBuf,
        session_path: PathBuf,
    },
}

#[derive(Clone)]
struct Selection {
    id: String,
    name: String,
    app_id: u32,
    login_hint: LoginHint,
    install_dir: PathBuf,
}

/// One successful fetch attempt for a catalog source. `entries == None` means
/// the server answered 304 Not Modified and the stored snapshot stays current.
#[derive(Debug, Clone)]
struct SourceUpdate {
    entries: Option<Vec<CatalogEntry>>,
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at: u64,
}

struct AppState {
    paths: DataPaths,
    settings: Settings,
    i18n: I18n,
    catalog: Catalog,
    queue: TaskQueue,
    credential_store: CredentialStore,
    selection: Option<Selection>,
    pending_secrets: BTreeMap<String, PendingSecrets>,
    stop: Arc<AtomicBool>,
    revision: u64,
    /// A quarantined queue file that was moved aside at startup, reported once.
    queue_quarantine: Option<PathBuf>,
    /// Startup warning from settings loading (corrupt file or future schema).
    settings_warning: Option<String>,
    /// Quarantined settings file path, when corrupt settings were reset.
    settings_recovery_path: Option<PathBuf>,
    /// A future settings schema is kept untouched; the session must not save over it.
    settings_read_only: bool,
    /// Used only while re-dispatching a Start command after the Steam warning.
    steam_confirmation_pending: bool,
    pending_steam_start: Option<Command>,
    /// Active task id + last progress timestamp for the 10-minute stall notice.
    stall_warning: Option<(String, u64)>,
    /// Unfinished install journals found on disk, keyed by target directory.
    pending_recoveries: Vec<RecoveryState>,
    staged_update: Option<PathBuf>,
    /// Install the prepared update as soon as the active task and queue settle.
    pending_update_after_tasks: bool,
    /// A download-and-verify pass is already running. Clicking the button again
    /// must not start a second download or write a second update session.
    update_check_in_flight: bool,
    /// Pause switch for the running update download, if any.
    update_download_gate: Option<crate::updater::DownloadGate>,
    /// URL and name of a source waiting for the one-time third-party notice.
    pending_source_add: Option<(String, String)>,
}

/// Load journals that still need an operator decision. A terminal journal is
/// evidence of work the installer already finished; it must not keep a task in
/// the recovery state after the queue has been resolved. Keeping it while the
/// queue still has the gate set preserves a retry path for a failed queue write.
fn staging_root_for_target(target_dir: &Path, fallback: &Path) -> PathBuf {
    target_dir
        .parent()
        .map(|parent| parent.join(".staging"))
        .unwrap_or_else(|| fallback.to_path_buf())
}

fn recovery_roots_for(paths: &DataPaths, settings: &Settings, queue: &TaskQueue) -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();
    roots.insert(paths.staging_dir());
    if let Some(root) = settings.servers_root.as_ref() {
        roots.insert(root.join(".staging"));
    }
    for directory in settings.install_overrides.values() {
        if let Some(parent) = directory.parent() {
            roots.insert(parent.join(".staging"));
        }
    }
    for task in queue.tasks() {
        if let Some(parent) = task.install_dir.parent() {
            roots.insert(parent.join(".staging"));
        }
    }
    roots.into_iter().collect()
}

/// Load journals that still need an operator decision. A terminal journal is
/// evidence of work the installer already finished; it must not keep a task in
/// the recovery state after the queue has been resolved. Keeping it while the
/// queue still has the gate set preserves a retry path for a failed queue write.
fn load_pending_recoveries(
    paths: &DataPaths,
    settings: &Settings,
    queue: &TaskQueue,
) -> Vec<RecoveryState> {
    let mut states = Vec::new();
    let mut seen = BTreeSet::new();
    for staging_root in recovery_roots_for(paths, settings, queue) {
        let recovery_root = staging_root.join(".recovery");
        let markers = crate::installer::read_recovery_markers(&recovery_root).unwrap_or_else(|error| {
            tracing::warn!(%error, path = %recovery_root.display(), "failed to read recovery journals");
            Vec::new()
        });
        for state in markers {
            if !seen.insert(state.session_id.clone()) {
                continue;
            }
            if state.phase == InstallPhase::Completed {
                let still_gated = queue
                    .tasks()
                    .iter()
                    .any(|task| task.recovery_required && task.install_dir == state.target_dir);
                if !still_gated {
                    match crate::installer::recovery_marker_path(&recovery_root, &state.session_id)
                    {
                        Ok(path) => {
                            if let Err(error) = std::fs::remove_file(&path) {
                                if error.kind() != std::io::ErrorKind::NotFound {
                                    tracing::warn!(%error, path = %path.display(), "failed to retire a stale recovery journal");
                                }
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "invalid session in a recovery journal")
                        }
                    }
                    continue;
                }
            }
            states.push(state);
        }
    }
    states.sort_by_key(|state| state.updated_at);
    states
}

impl AppState {
    fn initialize(paths: DataPaths) -> Result<Self> {
        let credential_store = CredentialStore::new(paths.data_dir());
        paths
            .initialize()
            .context("portable data directory is not writable")?;
        let loaded = load_settings(&paths.settings_file())?;
        let catalog = Catalog::load_from_paths(&paths);
        let (queue, quarantine) = TaskQueue::load_or_quarantine(&paths.tasks_file())
            .context("failed to load the task queue; the file was left untouched")?;
        let mut i18n = I18n::new(&loaded.settings.language);
        let _ = i18n.load_external_dir(&paths.locales_dir());
        // An interrupted switch is only recoverable through its journal, so the
        // startup scan must happen before any task is offered for retry.
        let pending_recoveries = load_pending_recoveries(&paths, &loaded.settings, &queue);
        let settings_warning = loaded.warning.clone();
        let settings_recovery_path = loaded.recovery_path.clone();
        let settings_read_only = loaded.read_only;
        let mut settings = loaded.settings;
        if settings_read_only {
            // Do not trap the operator in the first-run overlay for a settings
            // file this build deliberately refuses to modify.
            settings.setup_complete = true;
        }
        let mut state = Self {
            paths,
            settings,
            i18n,
            catalog,
            queue,
            credential_store,
            selection: None,
            pending_secrets: BTreeMap::new(),
            stop: Arc::new(AtomicBool::new(false)),
            revision: 0,
            queue_quarantine: quarantine,
            settings_warning,
            settings_recovery_path,
            settings_read_only,
            steam_confirmation_pending: false,
            pending_steam_start: None,
            stall_warning: None,
            pending_recoveries,
            staged_update: None,
            pending_update_after_tasks: false,
            update_check_in_flight: false,
            update_download_gate: None,
            pending_source_add: None,
        };
        state.offer_recommended_source();
        Ok(state)
    }

    /// Put the recommended community catalog in the source list once, disabled,
    /// so enabling it stays the operator's decision. `catalog_recommended_seeded`
    /// keeps a deleted source from coming back on the next launch.
    fn offer_recommended_source(&mut self) {
        if self.settings.catalog_recommended_seeded {
            return;
        }
        let path = self.paths.catalog_file();
        let already_listed = self
            .catalog
            .sources()
            .iter()
            .any(|source| source.url == RECOMMENDED_SOURCE_URL);
        if !already_listed {
            let name = self.i18n.t("catalog.source.recommended_name").to_string();
            if let Err(error) = self
                .catalog
                .add_source(RECOMMENDED_SOURCE_URL, &name, false, &path)
            {
                tracing::warn!(%error, "failed to offer the recommended catalog source");
            }
        }
        self.settings.catalog_recommended_seeded = true;
        if let Err(error) = self.persist_settings() {
            tracing::warn!(%error, "failed to persist the recommended source marker");
        }
    }

    /// A task whose target still has an unfinished journal must not be retried
    /// blindly: the journal, not the queue, knows whether `.previous` is parked.
    fn recovery_for(&self, install_dir: &std::path::Path) -> Option<&RecoveryState> {
        let expected = path_key(install_dir);
        self.pending_recoveries
            .iter()
            .find(|state| path_key(&state.target_dir) == expected)
    }

    fn recovery_for_task(&self, task: &Task) -> Option<&RecoveryState> {
        let target = path_key(&task.install_dir);
        self.pending_recoveries.iter().find(|state| {
            path_key(&state.target_dir) == target
                && (state.app_id == task.app_id || task.recovery_required)
        })
    }

    fn reload_pending_recoveries(&mut self) {
        self.pending_recoveries = load_pending_recoveries(&self.paths, &self.settings, &self.queue);
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn persist_settings(&self) -> Result<bool> {
        if self.settings_read_only {
            return Ok(false);
        }
        save_settings(&self.paths.settings_file(), &self.settings)
            .context("failed to persist settings")?;
        Ok(true)
    }

    fn commit_settings(&mut self, candidate: Settings) -> Result<()> {
        if self.settings_read_only {
            bail!(self.i18n.t("settings.read_only").to_string());
        }
        save_settings(&self.paths.settings_file(), &candidate)
            .context("failed to persist settings")?;
        self.settings = candidate;
        Ok(())
    }

    fn selection_for(&self, entry: &CatalogEntry) -> Selection {
        let safe = entry
            .name
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect::<String>();
        let safe = safe.trim_matches('-').to_string();
        let dir_name = if safe.is_empty() {
            format!("server-{}", entry.app_id)
        } else {
            format!("{safe}-{}", entry.app_id)
        };
        // A directory the operator picked for this App ID wins over the default
        // under the servers root; otherwise the pick would be forgotten as soon
        // as another game was selected.
        let install_dir = self
            .settings
            .install_overrides
            .get(&entry.app_id.to_string())
            .cloned()
            .unwrap_or_else(|| self.settings.servers_root(&self.paths).join(dir_name));
        Selection {
            id: entry.app_id.to_string(),
            name: if self.i18n.language() == Language::EnUs {
                entry.name.clone()
            } else {
                entry.label().to_string()
            },
            app_id: entry.app_id,
            login_hint: entry.login_hint,
            install_dir,
        }
    }

    fn start(&mut self, command: Command, tx: &mpsc::Sender<BackendEvent>) -> Result<()> {
        match command {
            Command::Start {
                id,
                app_id,
                name,
                install_dir,
                kind,
                options,
                password,
                beta_password,
                guard_code,
            } => {
                let mut options = *options;
                let steam_confirmed = std::mem::take(&mut self.steam_confirmation_pending);
                if app_id == 0 {
                    bail!("App ID must be greater than zero");
                }
                if self.recovery_for(&install_dir).is_some() {
                    bail!(self.i18n.t("recovery.start_blocked").to_string());
                }
                if self.queue.has_unfinished_app(app_id) {
                    bail!(self.i18n.t("error.duplicate_task").to_string());
                }
                if !options.anonymous {
                    let entered = options.username.as_deref().unwrap_or("").trim();
                    // A corrupt/missing saved store must not block a task that
                    // supplies its own password for this run.
                    let saved = self.credential_store.load().ok().flatten();
                    let username = if entered.is_empty() {
                        saved.as_ref().map(|item| item.username.clone())
                    } else {
                        Some(entered.to_string())
                    }
                    .ok_or_else(|| anyhow::anyhow!("account login requires a Steam username"))?;
                    let has_saved_password = saved
                        .as_ref()
                        .is_some_and(|item| item.username == username && !item.password.is_empty());
                    if password.is_empty() && !has_saved_password {
                        bail!("account login requires a password for this task or matching saved credentials");
                    }
                    options.username = Some(username);
                    if !steam_confirmed && crate::process::is_process_running("steam.exe") {
                        self.pending_steam_start = Some(Command::Start {
                            id,
                            app_id,
                            name,
                            install_dir,
                            kind,
                            options: Box::new(options),
                            password,
                            beta_password,
                            guard_code,
                        });
                        let _ = tx.send(BackendEvent::SteamConflict);
                        return Ok(());
                    }
                }
                let mut queued =
                    Task::new(id.clone(), app_id, name, kind, install_dir, now_seconds());
                queued.options = options;
                queued.staging_dir =
                    staging_root_for_target(&queued.install_dir, &self.paths.staging_dir())
                        .join(format!("{app_id}-{id}"));
                queued.log_path = self.paths.logs_dir().join(format!("{id}.log"));
                self.queue
                    .enqueue(queued)
                    .context("failed to enqueue task")?;
                self.pending_secrets.insert(
                    id,
                    PendingSecrets {
                        password,
                        beta_password,
                        guard_code,
                    },
                );
                self.touch();
                self.launch_next(tx)?;
            }
            Command::ConfirmSteamConflict => {
                if let Some(command) = self.pending_steam_start.take() {
                    self.steam_confirmation_pending = true;
                    self.start(command, tx)?;
                }
            }
            Command::CancelSteamConflict => {
                self.pending_steam_start = None;
                self.steam_confirmation_pending = false;
            }
            Command::Stop => self.stop.store(true, Ordering::Release),
            Command::PrepareUpdate { stop } => {
                self.queue.set_paused(true)?;
                self.pending_update_after_tasks = true;
                if stop {
                    self.stop.store(true, Ordering::Release);
                }
                self.touch();
                if self.queue.active_task().is_none() {
                    let _ = tx.send(BackendEvent::UpdateInstallReady);
                }
            }
            Command::Remove(id) => {
                let removed = self
                    .queue
                    .remove_task(&id)
                    .context("failed to remove queued task")?;
                self.pending_secrets.remove(&id);
                let message = self
                    .i18n
                    .format("notice.task_removed", &[("name", &removed.name)]);
                let _ = tx.send(BackendEvent::Notice {
                    message,
                    error: false,
                });
                self.touch();
            }
            Command::Retry(id) => {
                let task = self
                    .queue
                    .tasks()
                    .iter()
                    .find(|task| task.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("task {id} was not found"))?;
                if self.recovery_for(&task.install_dir).is_some() {
                    bail!(self.i18n.format(
                        "recovery.retry_blocked_detail",
                        &[("path", &task.install_dir.display().to_string())],
                    ));
                }
                if !task.options.anonymous {
                    bail!(self
                        .i18n
                        .t("error.account_retry_requires_new_task")
                        .to_string());
                }
                self.queue
                    .retry_terminal(&id)
                    .context("failed to retry task")?;
                self.touch();
                self.launch_next(tx)?;
            }
            Command::Recover { id, action } => {
                let task = self
                    .queue
                    .tasks()
                    .iter()
                    .find(|task| task.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("task {id} was not found"))?;
                let recovery = self.recovery_for_task(&task).cloned().ok_or_else(|| {
                    anyhow::anyhow!(
                        "no recovery journal was found for {}",
                        task.install_dir.display()
                    )
                })?;
                let root = crate::installer::recovery_root_for_target(&recovery.target_dir)?;
                let summary = crate::installer::recover(&root, &recovery.session_id, action)
                    .context("failed to apply the installation recovery action")?;
                let marker = summary
                    .recovery_marker
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("recovery did not return its journal path"))?;
                let next_status = match action {
                    RecoveryAction::CompleteSwitch => TaskStatus::Completed,
                    _ => TaskStatus::Stopped,
                };
                let message_key = match action {
                    RecoveryAction::CompleteSwitch => "recovery.done_complete",
                    RecoveryAction::RestorePrevious => "recovery.done_restore",
                    _ => "recovery.done_discard",
                };
                // Persist the queue before retiring the journal. If the queue
                // write fails, the task stays gated and the journal remains so
                // the operator can repeat the action after a restart.
                self.queue
                    .mark_recovery_resolved(&id, next_status)
                    .context("failed to clear the task recovery marker")?;
                // Once the queue is resolved a leftover journal is only stale
                // evidence; failing to delete it must not report recovery as
                // failed. The startup filter ignores it for an ungated task.
                if let Err(error) = std::fs::remove_file(&marker) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(%error, path = %marker.display(), "failed to retire recovery journal");
                    }
                }
                // Scripts are a per-run implementation detail. Retire their
                // containing task directory only after the recovery journal has
                // successfully moved to a terminal state.
                let script_dir = task
                    .log_path
                    .parent()
                    .map(|logs| logs.join(format!("script-{}", task.id)));
                if let Some(script_dir) = script_dir.filter(|path| path.is_dir()) {
                    if let Err(error) = std::fs::remove_dir_all(&script_dir) {
                        tracing::warn!(
                            %error,
                            path = %script_dir.display(),
                            "failed to remove temporary task directory after recovery"
                        );
                    }
                }
                self.pending_recoveries
                    .retain(|state| state.session_id != recovery.session_id);
                self.touch();
                let _ = tx.send(BackendEvent::RecoveryFinished {
                    title: self.i18n.t("recovery.done_title").to_string(),
                    message: format!("{} — {}", self.i18n.t(message_key), task.name),
                });
            }
            Command::ToggleQueue => {
                let paused = !self.queue.queue_paused();
                self.queue.set_paused(paused)?;
                self.touch();
                if !paused {
                    self.launch_next(tx)?;
                }
            }
            Command::InstallSteamcmd => {
                let manager = self.manager()?;
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let result = Runtime::new()
                        .context("failed to create Tokio runtime")
                        .and_then(|runtime| runtime.block_on(manager.ensure_ready(true)));
                    let event = match result {
                        Ok(status) => BackendEvent::Notice {
                            message: format!("SteamCMD ready: {}", status.executable.display()),
                            error: false,
                        },
                        Err(error) => BackendEvent::Notice {
                            message: redact(&format!("{error:#}")),
                            error: true,
                        },
                    };
                    let _ = tx.send(event);
                });
            }
            Command::RefreshVersions { force } => {
                let proxy_url = self.settings.normalized_proxy_url();
                let now = now_seconds();
                let app_ids = if force {
                    let mut ids: Vec<u32> = self
                        .catalog
                        .all_entries()
                        .map(|entry| entry.app_id)
                        .collect();
                    ids.sort_unstable();
                    ids.dedup();
                    ids
                } else {
                    // Startup only asks for what is missing or older than the
                    // cache window, so a normal launch costs a handful of calls.
                    self.catalog.stale_app_info_ids(now)
                };
                if app_ids.is_empty() {
                    let _ = tx.send(BackendEvent::VersionsFinished {
                        fetched: 0,
                        failed: 0,
                    });
                    return Ok(());
                }
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let result = Runtime::new()
                        .context("failed to create Tokio runtime")
                        .and_then(|runtime| {
                            runtime.block_on(async {
                                let client = crate::steamapi::AppInfoClient::with_proxy(
                                    proxy_url.as_deref(),
                                )?;
                                Ok::<_, anyhow::Error>(client.fetch_many(&app_ids, 4).await)
                            })
                        });
                    match result {
                        Ok(results) => {
                            let mut fetched = 0usize;
                            let mut failed = 0usize;
                            for (app_id, outcome) in results {
                                match outcome {
                                    Ok(info) => {
                                        fetched += 1;
                                        let _ = tx.send(BackendEvent::VersionInfo(info));
                                    }
                                    Err(error) => {
                                        failed += 1;
                                        tracing::debug!(app_id, %error, "app info lookup failed");
                                    }
                                }
                            }
                            let _ = tx.send(BackendEvent::VersionsFinished { fetched, failed });
                        }
                        Err(error) => {
                            tracing::warn!(%error, "version sweep failed");
                            let _ = tx.send(BackendEvent::VersionsFinished {
                                fetched: 0,
                                failed: app_ids.len(),
                            });
                        }
                    }
                });
            }
            Command::ClearCatalogCache => {
                let mut candidate = self.catalog.clone();
                let cleared = candidate.clear_cache();
                candidate
                    .save(&self.paths)
                    .context("failed to persist the cleared metadata cache")?;
                self.catalog = candidate;
                self.touch();
                let _ = tx.send(BackendEvent::Notice {
                    message: self.i18n.format(
                        "notice.catalog_cache_cleared",
                        &[("count", &cleared.to_string())],
                    ),
                    error: false,
                });
            }
            Command::AddCatalogSource { url, name } => {
                let path = self.paths.catalog_file();
                match self.catalog.add_source(&url, &name, true, &path) {
                    Ok(source) => {
                        self.touch();
                        let _ = tx.send(BackendEvent::Notice {
                            message: self.i18n.format(
                                "catalog.source.notice.added",
                                &[("name", source.display_name())],
                            ),
                            error: false,
                        });
                        let proxy_url = self.settings.normalized_proxy_url();
                        spawn_source_fetch(source, proxy_url, tx.clone());
                    }
                    Err(CatalogError::DuplicateSourceUrl(_)) => {
                        let _ = tx.send(BackendEvent::Notice {
                            message: self
                                .i18n
                                .t("catalog.source.notice.duplicate_url")
                                .to_string(),
                            error: true,
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(BackendEvent::Notice {
                            message: self.i18n.format(
                                "catalog.source.notice.save_failed",
                                &[("detail", &error.to_string())],
                            ),
                            error: true,
                        });
                    }
                }
            }
            Command::RefreshCatalogSource { id } => {
                let Some(source) = self.catalog.source_by_id(&id).cloned() else {
                    let _ = tx.send(BackendEvent::Notice {
                        message: format!("catalog source {id} was not found"),
                        error: true,
                    });
                    return Ok(());
                };
                let proxy_url = self.settings.normalized_proxy_url();
                spawn_source_fetch(source, proxy_url, tx.clone());
            }
            Command::RefreshAllCatalogSources => {
                let proxy_url = self.settings.normalized_proxy_url();
                for source in self
                    .catalog
                    .sources()
                    .iter()
                    .filter(|source| source.enabled)
                {
                    spawn_source_fetch(source.clone(), proxy_url.clone(), tx.clone());
                }
            }
            Command::RemoveCatalogSource { id } => {
                let path = self.paths.catalog_file();
                let name = self
                    .catalog
                    .source_by_id(&id)
                    .map(|source| source.display_name().to_owned())
                    .unwrap_or_else(|| id.clone());
                match self.catalog.remove_source(&id, &path) {
                    Ok(()) => {
                        self.touch();
                        let _ = tx.send(BackendEvent::Notice {
                            message: self
                                .i18n
                                .format("catalog.source.notice.removed", &[("name", &name)]),
                            error: false,
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(BackendEvent::Notice {
                            message: self.i18n.format(
                                "catalog.source.notice.save_failed",
                                &[("detail", &error.to_string())],
                            ),
                            error: true,
                        });
                    }
                }
            }
            Command::SetCatalogSourceEnabled { id, enabled } => {
                let path = self.paths.catalog_file();
                let source = self.catalog.source_by_id(&id).cloned();
                let name = source
                    .as_ref()
                    .map(|source| source.display_name().to_owned())
                    .unwrap_or_else(|| id.clone());
                match self.catalog.set_source_enabled(&id, enabled, &path) {
                    Ok(()) => {
                        self.touch();
                        let key = if enabled {
                            "catalog.source.notice.enabled"
                        } else {
                            "catalog.source.notice.disabled"
                        };
                        let _ = tx.send(BackendEvent::Notice {
                            message: self.i18n.format(key, &[("name", &name)]),
                            error: false,
                        });
                        // Enabling a source that was never fetched (the
                        // recommended one starts disabled) pulls it once;
                        // otherwise re-enabling only reveals the stored snapshot.
                        if let Some(mut source) = source {
                            if enabled && source.last_fetched_at.is_none() {
                                source.enabled = true;
                                let proxy_url = self.settings.normalized_proxy_url();
                                spawn_source_fetch(source, proxy_url, tx.clone());
                            }
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(BackendEvent::Notice {
                            message: self.i18n.format(
                                "catalog.source.notice.save_failed",
                                &[("detail", &error.to_string())],
                            ),
                            error: true,
                        });
                    }
                }
            }
            Command::TestProxy => {
                let proxy_url = self.settings.normalized_proxy_url();
                let tx = tx.clone();
                let success_text = self.i18n.t("settings.proxy_test_success").to_string();
                let failure_prefix = self.i18n.t("settings.proxy_test_failed").to_string();
                std::thread::spawn(move || {
                    let result = Runtime::new()
                        .context("failed to create Tokio runtime")
                        .and_then(|runtime| {
                            runtime.block_on(async {
                                let client = crate::steamapi::AppInfoClient::with_proxy(
                                    proxy_url.as_deref(),
                                )?;
                                client.fetch(740).await
                            })
                        });
                    let event = match result {
                        Ok(_) => BackendEvent::ProxyTested {
                            message: success_text,
                        },
                        Err(error) => BackendEvent::ProxyTested {
                            message: format!("{failure_prefix}: {error:#}"),
                        },
                    };
                    let _ = tx.send(event);
                });
            }
            Command::ExportDiagnostics => {
                let paths = self.paths.clone();
                let settings = self.settings.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let target = paths.logs_dir().join("diagnostics.json");
                    let target_for_report = target.clone();
                    let result = diagnostics::collect(DiagnosticsOptions {
                        application_data_dir: paths.data_dir(),
                        steamcmd_path: settings.steamcmd_path.clone(),
                        probe_steamcmd: false,
                        steamcmd_working_dir: None,
                        include_file_details: true,
                    })
                    .and_then(|report| diagnostics::export_json(&report, &target_for_report))
                    .map(|()| target);
                    let _ = tx.send(match result {
                        Ok(path) => BackendEvent::Notice {
                            message: format!("diagnostics exported: {}", path.display()),
                            error: false,
                        },
                        Err(error) => BackendEvent::Notice {
                            message: format!("{error:#}"),
                            error: true,
                        },
                    });
                });
            }
            Command::CheckUpdates {
                download: download_requested,
            } => {
                // A second click while a download-and-verify pass is running would
                // start another download and write a competing update session.
                if download_requested {
                    if self.update_check_in_flight {
                        return Ok(());
                    }
                    self.update_check_in_flight = true;
                }
                let repository = REPOSITORY;
                let proxy_url = self.settings.normalized_proxy_url();
                let channel = self.settings.update_channel;
                let tx = tx.clone();
                let download = download_requested;
                let data_dir = self.paths.data_dir();
                let exe = std::env::current_exe()?;
                let gate = if download {
                    let gate = crate::updater::DownloadGate::new();
                    self.update_download_gate = Some(gate.clone());
                    Some(gate)
                } else {
                    None
                };
                if download {
                    let _ = tx.send(BackendEvent::UpdateDownloading);
                } else {
                    let _ = tx.send(BackendEvent::UpdateChecking);
                }
                std::thread::spawn(move || {
                    let progress_tx = tx.clone();
                    let status_tx = tx.clone();
                    let last_percent = Arc::new(Mutex::new(None::<u64>));
                    let last_progress = Arc::new(Mutex::new((0u64, None::<u64>)));
                    let last_progress_for_callback = last_progress.clone();
                    let result = (move || -> std::result::Result<UpdateOutcome, crate::updater::UpdateError> {
                        let runtime =
                            Runtime::new().map_err(crate::updater::UpdateError::Io)?;
                        runtime.block_on(async {
                            let client =
                                GitHubClient::with_proxy(repository, proxy_url.as_deref())?;
                            let release = client.release_for_channel(channel).await?;
                            if !release.version_is_newer(VERSION)? {
                                return Ok(UpdateOutcome::UpToDate(release.tag_name));
                            }
                            if !download {
                                return Ok(UpdateOutcome::Available(release.tag_name));
                            }
                            let _ = status_tx.send(BackendEvent::UpdateDownloading);
                            // A download without a verified checksum, an
                            // atomic replacement and a helper hand-off would
                            // corrupt the running EXE, so it is prepared here
                            // and only published by the helper process.
                            let progress = move |done: u64, total: u64| {
                                let total = (total > 0).then_some(total);
                                if let Ok(mut last) = last_progress_for_callback.lock() {
                                    *last = (done, total);
                                }
                                let percent =
                                    total.map(|total| done.saturating_mul(100) / total.max(1));
                                let publish = last_percent
                                    .lock()
                                    .map(|mut last| {
                                        let changed = *last != percent;
                                        *last = percent;
                                        changed
                                    })
                                    .unwrap_or(false);
                                if publish {
                                    let _ = progress_tx.send(BackendEvent::UpdateProgress {
                                        downloaded: done,
                                        total,
                                    });
                                }
                            };
                            let downloaded = crate::updater::download_and_verify(
                                &client,
                                &release,
                                &data_dir,
                                Some(&progress),
                                gate.as_ref(),
                            )
                            .await?;
                            let _ = status_tx.send(BackendEvent::UpdateVerifying);
                            let mut session =
                                crate::updater::UpdateSession::new(&data_dir, &downloaded, &exe)?;
                            let store = crate::updater::SessionStore::new(&data_dir);
                            store.save(&session)?;
                            session.touch();
                            Ok(UpdateOutcome::Ready {
                                version: release.tag_name,
                                path: downloaded.path,
                                session_path: store.path().to_path_buf(),
                            })
                        })
                    })();
                    let event = match result {
                        Ok(UpdateOutcome::UpToDate(version)) => BackendEvent::UpToDate { version },
                        Ok(UpdateOutcome::Available(version)) => {
                            BackendEvent::UpdateAvailable { version }
                        }
                        Ok(UpdateOutcome::Ready {
                            version,
                            path,
                            session_path,
                        }) => BackendEvent::UpdateReady {
                            version,
                            path,
                            session_path,
                        },
                        Err(crate::updater::UpdateError::Paused) => {
                            let (downloaded, total) = last_progress
                                .lock()
                                .map(|progress| *progress)
                                .unwrap_or((0, None));
                            BackendEvent::UpdatePaused { downloaded, total }
                        }
                        // A failed update check is background information, not a
                        // failed user action: it must not repaint the task status
                        // bar as an error, and a raw API body must not be dumped
                        // into the notice line.
                        Err(error) => BackendEvent::UpdateCheckFailed(summarize_update_error(
                            &format!("{error:#}"),
                        )),
                    };
                    let _ = tx.send(event);
                    if download {
                        let _ = tx.send(BackendEvent::UpdateCheckSettled);
                    }
                });
            }
            Command::PauseUpdateDownload => {
                if let Some(gate) = &self.update_download_gate {
                    gate.pause();
                }
            }
            Command::PersistSettings => {
                self.persist_settings()?;
            }
            Command::Quit => {}
        }
        Ok(())
    }

    fn manager(&self) -> Result<SteamcmdManager> {
        let manager = match self.settings.steamcmd_source {
            SteamCmdSource::Manual => match &self.settings.steamcmd_path {
                Some(path) => {
                    SteamcmdManager::manual(path.clone()).context("invalid manual SteamCMD path")
                }
                None => bail!("select an existing steamcmd.exe first"),
            },
            SteamCmdSource::Managed => SteamcmdManager::automatic(self.paths.steamcmd_dir()),
        }?;
        Ok(manager.with_proxy(self.settings.normalized_proxy_url()))
    }

    fn launch_next(&mut self, tx: &mpsc::Sender<BackendEvent>) -> Result<()> {
        if self.queue.queue_paused() || self.queue.active_task().is_some() {
            return Ok(());
        }
        if let Some(task) = self.queue.next_queued() {
            if self.recovery_for(&task.install_dir).is_some() {
                let id = task.id.clone();
                self.queue.fail(
                    &id,
                    self.i18n.t("recovery.start_blocked").to_string(),
                    now_seconds(),
                )?;
                self.touch();
                return self.launch_next(tx);
            }
        }
        // Resolve the manager before claiming a task: a configuration error must
        // not leave a task parked in Preparing with no worker behind it.
        let manager = match self.manager() {
            Ok(manager) => manager,
            Err(error) => {
                let message = format!("{error:#}");
                let Some(task) = self.queue.next_queued().map(|task| task.id.clone()) else {
                    return Ok(());
                };
                self.queue.fail(&task, message, now_seconds())?;
                self.touch();
                return self.launch_next(tx);
            }
        };
        let Some(task) = self.queue.start_next(now_seconds())? else {
            return Ok(());
        };
        let estimated_bytes = self
            .catalog
            .download_size(task.app_id)
            .and_then(|(windows, shared)| windows.or(shared));
        let secrets = self.pending_secrets.remove(&task.id).unwrap_or_default();
        let store = self.credential_store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let staging_root = self.paths.staging_dir();
        let event_tx = tx.clone();
        let task_id = task.id.clone();
        let job = WorkerJob {
            manager,
            store,
            task,
            secrets,
            staging_root,
            estimated_bytes,
            stop,
        };
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Runtime::new()
                    .context("failed to create Tokio runtime")
                    .and_then(|runtime| runtime.block_on(run_one(job, event_tx.clone())))
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("task worker panicked")));
            let (status, error, anonymous_rejected) = match result {
                Ok(()) => (TaskStatus::Completed, None, false),
                Err(error) => {
                    let message = redact(&format!("{error:#}"));
                    let anonymous_rejected = error
                        .downcast_ref::<crate::installer::AnonymousLoginRejected>()
                        .is_some();
                    let status = if error
                        .downcast_ref::<crate::installer::InstallStopped>()
                        .is_some()
                    {
                        TaskStatus::Stopped
                    } else {
                        TaskStatus::Failed
                    };
                    (status, Some(message), anonymous_rejected)
                }
            };
            // A worker must always publish a terminal event; otherwise the queue
            // stays blocked on an active task that no longer exists.
            let _ = event_tx.send(BackendEvent::Finished {
                id: task_id,
                status,
                error,
                anonymous_rejected,
            });
        });
        self.touch();
        Ok(())
    }

    fn finish(
        &mut self,
        id: &str,
        status: TaskStatus,
        error: Option<&str>,
        tx: &mpsc::Sender<BackendEvent>,
    ) -> Result<()> {
        if let Some(task) = self.queue.tasks().iter().find(|task| task.id == id) {
            if status == TaskStatus::Completed && task.status != TaskStatus::Finalizing {
                self.queue
                    .transition(id, TaskStatus::Finalizing, now_seconds())?;
            }
        }
        // The task row is where a failure is read later; a notice line is
        // transient. Record the reason on the row so reopening the tasks page
        // still explains why the task ended.
        if status == TaskStatus::Failed {
            if let Some(message) = error.filter(|message| !message.is_empty()) {
                self.queue.fail(id, message, now_seconds())?;
            } else {
                self.queue.transition(id, status, now_seconds())?;
            }
        } else {
            self.queue.transition(id, status, now_seconds())?;
        }
        self.reload_pending_recoveries();
        self.touch();
        self.launch_next(tx)
    }

    fn can_start(&self) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            selection.app_id > 0
                && !selection.install_dir.as_os_str().is_empty()
                && !self.queue.has_unfinished_app(selection.app_id)
                && self.recovery_for(&selection.install_dir).is_none()
        })
    }

    /// Remember the install directory the operator picked for one App ID.
    /// Persisted immediately: a crash after picking must not lose a path the
    /// operator chose by hand, and the default under the servers root would
    /// otherwise come back on the next selection.
    fn set_install_override(&mut self, app_id: u32, directory: PathBuf) -> Result<()> {
        if app_id == 0 {
            bail!("App ID must be greater than zero");
        }
        if !directory.is_absolute() {
            bail!(self.i18n.format(
                "error.install_dir_must_be_absolute",
                &[("path", &directory.display().to_string())],
            ));
        }
        if self.settings_read_only {
            bail!(self.i18n.t("settings.read_only").to_string());
        }
        let mut candidate = self.settings.clone();
        candidate
            .install_overrides
            .insert(app_id.to_string(), directory);
        self.commit_settings(candidate)?;
        self.touch();
        Ok(())
    }

    /// Remove a user-created catalog entry. Built-in featured entries are not
    /// user data and stay untouched; only `custom` rows may be deleted.
    fn delete_custom_entry(&mut self, app_id: u32) -> Result<()> {
        let is_custom = self
            .catalog
            .custom()
            .iter()
            .any(|entry| entry.app_id == app_id);
        if !is_custom {
            bail!(self.i18n.format(
                "error.builtin_catalog_cannot_delete",
                &[("id", &app_id.to_string())],
            ));
        }
        // Persist the candidate snapshot first; the in-memory catalog and the
        // current selection only change once the file was actually written.
        self.catalog
            .remove_custom_transaction(app_id, &self.paths.catalog_file())
            .context("failed to remove custom entry")?;
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.app_id == app_id)
        {
            let fallback = self.catalog.featured().first().cloned();
            self.selection = fallback.map(|entry| self.selection_for(&entry));
        }
        self.touch();
        Ok(())
    }
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn string_vec(model: &[String]) -> ModelRc<slint::SharedString> {
    let values: Vec<slint::SharedString> = model
        .iter()
        .map(|line| slint::SharedString::from(line.as_str()))
        .collect();
    let model: VecModel<slint::SharedString> = VecModel::from(values);
    ModelRc::new(model)
}

fn push_ui_log(lines: &mut Vec<String>, text: &str) {
    lines.push(redact(text));
    let excess = lines.len().saturating_sub(UI_LOG_LINES);
    if excess > 0 {
        lines.drain(..excess);
    }
}

fn game_model(
    entries: &[&CatalogEntry],
    catalog: &Catalog,
    i18n: &I18n,
    settings: &Settings,
) -> ModelRc<GameItem> {
    let rows: Vec<GameItem> = entries
        .iter()
        .map(|entry| GameItem {
            id: entry.app_id.to_string().into(),
            name: if i18n.language() == Language::EnUs {
                entry.name.as_str()
            } else {
                entry.label()
            }
            .into(),
            app_id: entry.app_id.to_string().into(),
            login_hint: match entry.login_hint {
                LoginHint::Anonymous => i18n.t("task.anonymous"),
                LoginHint::Account => i18n.t("task.account"),
                LoginHint::Unknown => i18n.t("task.login_unknown"),
            }
            .into(),
            note: entry.notes.clone().unwrap_or_default().into(),
            version: match catalog.latest_build(entry.app_id) {
                Some((build, _)) => format!("build {build}").into(),
                None => i18n.t("version.unknown").into(),
            },
            featured: !entry.custom,
            favorite: settings.favorites.contains(&entry.app_id),
            badge: catalog.entry_source_label(entry).unwrap_or_default().into(),
        })
        .collect();
    let model: VecModel<GameItem> = VecModel::from(rows);
    ModelRc::new(model)
}

fn visible_entries<'a>(
    state: &'a AppState,
    query: &str,
    filter: i32,
    genre: &str,
) -> Vec<&'a CatalogEntry> {
    filter_catalog_entries(
        state.catalog.snapshot().search(query),
        filter,
        &state.settings.favorites,
        genre,
    )
}

fn filter_catalog_entries<'a>(
    entries: Vec<&'a CatalogEntry>,
    filter: i32,
    favorites: &std::collections::BTreeSet<u32>,
    genre: &str,
) -> Vec<&'a CatalogEntry> {
    entries
        .into_iter()
        .filter(|entry| match filter {
            1 => !entry.custom,
            2 => favorites.contains(&entry.app_id),
            _ => true,
        })
        // An empty genre means "any". A custom entry has no genre at all, so a
        // genre filter necessarily hides it rather than showing it under
        // "no genre".
        .filter(|entry| genre.is_empty() || entry.genres().any(|value| value == genre))
        .collect()
}

async fn fetch_source_update(
    client: &ManifestClient,
    source: &CatalogSource,
) -> std::result::Result<SourceUpdate, SourceError> {
    let outcome = client
        .fetch(
            &source.id,
            &source.url,
            source.etag.as_deref(),
            source.last_modified.as_deref(),
        )
        .await?;
    Ok(match outcome {
        ManifestOutcome::Modified {
            entries,
            etag,
            last_modified,
        } => SourceUpdate {
            entries: Some(entries),
            etag,
            last_modified,
            fetched_at: now_seconds(),
        },
        ManifestOutcome::NotModified => SourceUpdate {
            entries: None,
            etag: None,
            last_modified: None,
            fetched_at: now_seconds(),
        },
    })
}

fn spawn_source_fetch(
    source: CatalogSource,
    proxy_url: Option<String>,
    tx: mpsc::Sender<BackendEvent>,
) {
    std::thread::spawn(move || {
        let id = source.id.clone();
        let outcome = match ManifestClient::with_proxy(proxy_url.as_deref()) {
            Ok(client) => match Runtime::new() {
                Ok(runtime) => runtime.block_on(fetch_source_update(&client, &source)),
                Err(error) => Err(SourceError::new(
                    SourceErrorKind::Network,
                    format!("failed to create Tokio runtime: {error}"),
                )),
            },
            Err(error) => Err(SourceError::new(
                SourceErrorKind::Network,
                error.to_string(),
            )),
        };
        let _ = tx.send(BackendEvent::CatalogSourceUpdated { id, outcome });
    });
}

fn catalog_source_model(state: &AppState) -> ModelRc<CatalogSourceItem> {
    let rows: Vec<CatalogSourceItem> = state
        .catalog
        .sources()
        .iter()
        .map(|source| {
            let status = if let Some(error) = &source.last_error {
                state
                    .i18n
                    .format("catalog.source.status_error", &[("detail", error)])
            } else if let Some(fetched_at) = source.last_fetched_at {
                let when =
                    format_build_time(Some(fetched_at as i64)).unwrap_or_else(|| "—".to_string());
                state
                    .i18n
                    .format("catalog.source.last_refresh", &[("time", &when)])
            } else {
                state.i18n.t("catalog.source.never_refreshed").to_string()
            };
            let status = if source.enabled {
                status
            } else {
                format!(
                    "{} · {}",
                    state.i18n.t("catalog.source.status_disabled"),
                    status
                )
            };
            CatalogSourceItem {
                id: source.id.clone().into(),
                name: source.display_name().to_owned().into(),
                url: source.url.clone().into(),
                status: status.into(),
                enabled: source.enabled,
            }
        })
        .collect();
    let model: VecModel<CatalogSourceItem> = VecModel::from(rows);
    ModelRc::new(model)
}

fn localized_text(i18n: &I18n) -> UiText {
    let text = |key: &str| -> slint::SharedString { i18n.t(key).into() };
    UiText {
        setup_welcome: text("first_run.welcome"),
        setup_source: text("first_run.source"),
        setup_directory: text("first_run.directory"),
        setup_ready: text("first_run.finish"),
        setup_welcome_body: text("first_run.welcome_body"),
        setup_source_body: text("first_run.source_body"),
        setup_directory_body: text("first_run.directory_body"),
        setup_ready_body: text("first_run.finish_body"),
        back: text("action.back"),
        next: text("action.next"),
        start: text("action.start_using"),
        managed: text("settings.steamcmd.managed"),
        manual: text("settings.steamcmd.manual"),
        browse: text("action.browse"),
        choose: text("action.choose_directory"),

        nav_download: text("nav.download_page"),
        nav_tasks: text("nav.tasks_page"),
        nav_settings: text("nav.settings_page"),
        portable: text("shell.portable"),
        page_download: text("nav.download_page"),
        page_tasks: text("nav.tasks_page"),
        page_settings: text("nav.settings_page"),
        subtitle_download: text("page.download_subtitle"),
        subtitle_tasks: text("page.tasks_subtitle"),
        subtitle_settings: text("page.settings_subtitle"),
        queue_paused: text("status.paused"),
        diagnostics: text("action.diagnostics"),
        ok: text("action.ok"),
        exit: text("action.exit"),
        exit_title: text("exit.title"),
        exit_body: text("exit.body"),
        hide_window: text("action.hide_window"),

        search_placeholder: text("catalog.search_placeholder"),
        filter_all: text("catalog.filter_all"),
        filter_featured: text("catalog.filter_featured"),
        filter_favorites: text("catalog.filter_favorites"),
        genre_all: text("catalog.genre_all"),
        favorite_add: text("catalog.favorite_add"),
        favorite_remove: text("catalog.favorite_remove"),
        refresh_versions: text("action.refresh_versions"),
        no_games: text("catalog.empty"),
        manual_app_id: text("catalog.manual_app_id"),
        app_id_placeholder: text("catalog.app_id_example"),
        add_custom: text("action.add_custom"),

        install_directory: text("task.install_dir"),
        install_dir_placeholder: text("catalog.install_dir_placeholder"),
        open: text("action.open_folder"),
        login_method: text("task.login"),
        anonymous_login: text("task.anonymous"),
        steam_account: text("task.account"),
        account_scope: text("catalog.account_scope"),
        username_placeholder: text("catalog.username_placeholder"),
        password_placeholder: text("catalog.password_placeholder"),
        guard_placeholder: text("catalog.guard_placeholder"),
        advanced_closed: text("catalog.advanced_closed"),
        advanced_open: text("catalog.advanced_open"),
        beta_branch_placeholder: text("catalog.beta_branch_placeholder"),
        beta_password_placeholder: text("catalog.beta_password_placeholder"),

        pause_queue: text("action.pause_queue"),
        resume_queue: text("action.resume_queue"),
        log_folder: text("action.log_folder"),
        start_download: text("action.start_download"),
        logs: text("action.logs"),
        stop_task: text("action.stop_task"),
        complete_switch: text("action.complete_switch"),
        restore_previous: text("action.restore_previous"),
        discard_staging: text("action.discard_staging"),
        handle_recovery: text("action.handle_recovery"),
        recovery_title: text("recovery.title"),
        recovery_body: text("recovery.body"),
        recovery_recommended: text("recovery.recommended"),
        recovery_complete_effect: text("recovery.complete_effect"),
        recovery_complete_detail: text("recovery.complete_detail"),
        recovery_restore_effect: text("recovery.restore_effect"),
        recovery_restore_detail: text("recovery.restore_detail"),
        recovery_discard_effect: text("recovery.discard_effect"),
        recovery_discard_detail: text("recovery.discard_detail"),
        recovery_unavailable_complete: text("recovery.unavailable_complete"),
        recovery_unavailable_restore: text("recovery.unavailable_restore"),
        recovery_unavailable_discard: text("recovery.unavailable_discard"),
        recovery_none_available: text("recovery.none_available"),
        recovery_choose_hint: text("recovery.choose_hint"),
        recovery_confirm_idle: text("recovery.confirm_idle"),
        retry: text("action.retry"),
        remove: text("action.remove"),
        empty_tasks: text("task.empty_tasks"),

        steamcmd_management: text("settings.steamcmd_management"),
        source: text("settings.source"),
        manual_path_placeholder: text("settings.manual_path_placeholder"),
        open_location: text("action.open_location"),
        auto_download: text("action.auto_download"),
        server_directory: text("settings.server_directory"),
        default_root: text("settings.default_root"),
        root_placeholder: text("settings.root_placeholder"),
        network: text("settings.network"),
        proxy: text("settings.proxy_server"),
        proxy_placeholder: text("settings.proxy_placeholder"),
        proxy_hint: text("settings.proxy_hint"),
        test_proxy: text("action.test_proxy"),
        testing_proxy: text("action.testing_proxy"),
        clear_catalog_cache: text("action.clear_catalog_cache"),

        account_credentials: text("settings.account_credentials"),
        save_username: text("settings.save_username"),
        save_password: text("settings.save_password"),
        credential_hint: text("settings.credential_hint"),
        appearance_language: text("settings.appearance_language"),
        theme: text("settings.theme"),
        theme_system: text("settings.theme.system"),
        dark: text("settings.theme.dark"),
        light: text("settings.theme.light"),
        language: text("settings.language"),
        chinese: text("settings.language.chinese"),
        english: text("settings.language.english"),
        appearance_hint: text("settings.appearance_hint"),

        program_update: text("settings.program_update"),
        auto_check: text("settings.auto_update"),
        update_channel: text("settings.update_channel"),
        stable: text("settings.channel.stable"),
        preview: text("settings.channel.preview"),
        check_updates: text("action.check_updates"),
        checking_updates: text("action.checking_updates"),
        download_update: text("action.download_update"),
        pause_update: text("action.pause_update"),
        resume_update: text("action.resume_update"),
        quit_and_install_update: text("action.quit_and_install_update"),
        update_confirm_title: text("update.confirm_title"),
        update_confirm_body: text("update.confirm_body"),
        update_wait_task: text("update.wait_task"),
        update_stop_all: text("update.stop_all"),
        update_cancel: text("update.cancel"),
        steam_conflict_title: text("steam.conflict_title"),
        steam_conflict_body: text("steam.conflict_body"),
        steam_conflict_continue: text("steam.conflict_continue"),
        steam_conflict_cancel: text("steam.conflict_cancel"),
        export_diagnostics: text("settings.diagnostics"),
        quit_app: text("action.quit_app"),
        view_logs: text("action.view_logs"),
        no_logs: text("task.no_logs"),
        cancel: text("action.cancel"),
        catalog_sources: text("settings.catalog_sources"),
        catalog_sources_hint: text("settings.catalog_sources_hint"),
        catalog_sources_auto: text("settings.catalog_sources_auto"),
        source_empty: text("catalog.source.empty"),
        source_add: text("catalog.source.add"),
        source_refresh: text("catalog.source.refresh"),
        source_refresh_all: text("catalog.source.refresh_all"),
        source_enable: text("catalog.source.enable"),
        source_disable: text("catalog.source.disable"),
        source_remove: text("catalog.source.remove"),
        source_name_placeholder: text("catalog.source.name_placeholder"),
        source_url_placeholder: text("catalog.source.url_placeholder"),
        source_add_title: text("catalog.source.add_title"),
        source_notice_title: text("catalog.source.notice_title"),
        source_notice_body: text("catalog.source.notice_body"),
        source_notice_confirm: text("catalog.source.notice_confirm"),
    }
}

fn tray_labels(i18n: &I18n) -> TrayLabels {
    TrayLabels {
        show_window: i18n.t("action.show_window").to_string(),
        quit: i18n.t("action.quit_app").to_string(),
        tooltip: APP_NAME.to_string(),
    }
}

fn request_quit(state: &Arc<Mutex<AppState>>, tx: &mpsc::Sender<Command>) {
    if let Ok(state) = state.lock() {
        state.stop.store(true, Ordering::Release);
    }
    let _ = tx.send(Command::Quit);
    let _ = slint::quit_event_loop();
}

fn update_session_feedback(
    i18n: &I18n,
    session: &crate::updater::UpdateSession,
) -> Option<(String, String)> {
    let reason = session
        .failure_reason
        .as_deref()
        .map(redact)
        .unwrap_or_else(|| i18n.t("update.result.unknown_reason").to_string());
    match session.phase {
        crate::updater::UpdatePhase::Completed => Some((
            i18n.t("update.result.completed_title").to_string(),
            i18n.format(
                "update.result.completed_body",
                &[("version", &session.to_version)],
            ),
        )),
        crate::updater::UpdatePhase::RolledBack => Some((
            i18n.t("update.result.rolled_back_title").to_string(),
            i18n.format(
                "update.result.rolled_back_body",
                &[("version", &session.from_version), ("reason", &reason)],
            ),
        )),
        crate::updater::UpdatePhase::Failed => Some((
            i18n.t("update.result.failed_title").to_string(),
            i18n.format("update.result.failed_body", &[("reason", &reason)]),
        )),
        _ => None,
    }
}

fn spawn_staged_update(state: &AppState) -> Result<(), String> {
    let session_path = state
        .staged_update
        .as_ref()
        .ok_or_else(|| "update session is not prepared".to_string())?;
    crate::updater::HelperPlan::for_current_executable(session_path)
        .and_then(|plan| plan.spawn().map(|_| ()))
        .map_err(|error| error.to_string())
}

/// `2026-11-30 22:30` in local time, or `None` when the source had no stamp.
fn format_build_time(time: Option<i64>) -> Option<String> {
    let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp(time?, 0)?;
    Some(
        stamp
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
    )
}

fn task_model(state: &AppState) -> ModelRc<TaskItem> {
    let rows: Vec<TaskItem> = state
        .queue
        .tasks()
        .iter()
        .map(|task| {
            let recovery = state.recovery_for_task(task);
            let options = recovery.map(RecoveryState::available_actions);
            TaskItem {
                id: task.id.clone().into(),
                name: task.name.clone().into(),
                app_id: task.app_id.to_string().into(),
                status: if recovery.is_some() {
                    state.i18n.t("task.recovery_required")
                } else {
                    state.i18n.task_status(task.status)
                }
                .into(),
                progress: task
                    .progress
                    .percent
                    .map(|p| format!("{p:.1}%"))
                    .unwrap_or_else(|| "—".into())
                    .into(),
                install_dir: task.install_dir.display().to_string().into(),
                error: task.error.clone().unwrap_or_default().into(),
                removable: recovery.is_none()
                    && (task.status == TaskStatus::Queued || task.status.is_terminal()),
                // A task that still needs journal recovery is not retryable: doing
                // so would hide a parked `.previous` directory from the operator.
                retryable: task_is_retryable(task, recovery),
                recovery_required: recovery.is_some(),
                recovery_recommended: recovery
                    .map(|state| match state.recommended_action() {
                        RecoveryAction::CompleteSwitch => 0,
                        RecoveryAction::RestorePrevious => 1,
                        RecoveryAction::DiscardStaging => 2,
                        RecoveryAction::KeepPrevious => 1,
                    })
                    .unwrap_or(-1),
                recovery_can_complete: options.is_some_and(|options| options.complete_switch),
                recovery_can_restore: options.is_some_and(|options| options.restore_previous),
                recovery_can_discard: options.is_some_and(|options| options.discard_staging),
                log_available: task.log_path.is_file(),
            }
        })
        .collect();
    let model: VecModel<TaskItem> = VecModel::from(rows);
    ModelRc::new(model)
}

fn task_is_retryable(task: &Task, recovery: Option<&RecoveryState>) -> bool {
    task.status.is_terminal()
        && task.status != TaskStatus::Completed
        && task.options.anonymous
        && recovery.is_none()
}

fn system_prefers_dark() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
        use windows_sys::Win32::System::Registry::{
            RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
        };
        let subkey: Vec<u16> = std::ffi::OsStr::new(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
        )
        .encode_wide()
        .chain(Some(0))
        .collect();
        let value: Vec<u16> = std::ffi::OsStr::new("AppsUseLightTheme")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut data = 1_u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status: WIN32_ERROR = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut data as *mut u32).cast(),
                &mut size,
            )
        };
        status == ERROR_SUCCESS && data == 0
    }
    #[cfg(not(windows))]
    true
}

fn set_dark(ui: &MainWindow, settings: &Settings) {
    let dark = match settings.theme {
        Theme::Dark => true,
        Theme::Light => false,
        Theme::System => system_prefers_dark(),
    };
    ui.set_dark(dark);
}

/// Apply the embedded application icon to this process's top-level windows.
///
/// winit registers its window class with `hIcon: 0` and never calls
/// `WM_SETICON`, so Windows falls back to the generic placeholder in the title
/// bar even though the EXE carries the icon. The icon resource compiled by
/// `build.rs` has ID 1; it is loaded here and pushed to every visible window
/// owned by this process, which also covers the taskbar button.
#[cfg(windows)]
fn apply_window_icons() {
    use std::ffi::c_void;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, LoadImageW, SendMessageW, HICON,
        IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, SM_CXICON, SM_CXSMICON, WM_SETICON,
    };

    // `LoadImageW` takes the module instance; the EXE itself owns the resource,
    // so the module handle of the current process is used.
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    const RESOURCE_ID: usize = 1;
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    if module.is_null() {
        return;
    }
    // Two sizes: the large icon for Alt-Tab and the taskbar, the small one for
    // the title bar. Both come from the same multi-size .ico.
    let load = |size: i32| -> HICON {
        unsafe {
            LoadImageW(
                module,
                RESOURCE_ID as *const u16,
                IMAGE_ICON,
                size,
                size,
                LR_SHARED,
            )
        }
    };
    let large =
        load(unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(SM_CXICON) });
    let small =
        load(unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(SM_CXSMICON) });
    let _ = LR_DEFAULTSIZE;
    if large.is_null() && small.is_null() {
        return;
    }

    struct Context {
        pid: u32,
        large: HICON,
        small: HICON,
    }
    let mut context = Context {
        pid: std::process::id(),
        large,
        small,
    };

    unsafe extern "system" fn visit(hwnd: HICON, param: isize) -> i32 {
        // SAFETY: `param` is the `&mut Context` passed below and stays alive for
        // the whole enumeration.
        let context = &mut *(param as *mut Context);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == context.pid && IsWindowVisible(hwnd) != 0 {
            if !context.large.is_null() {
                SendMessageW(hwnd, WM_SETICON, 1, context.large as isize);
            }
            if !context.small.is_null() {
                SendMessageW(hwnd, WM_SETICON, 0, context.small as isize);
            }
        }
        1
    }

    unsafe {
        EnumWindows(Some(visit), &mut context as *mut Context as isize);
    }
}

#[cfg(not(windows))]
fn apply_window_icons() {}

fn refresh(ui: &MainWindow, state: &AppState, log_lines: &[String], rendered_revision: &mut u64) {
    if *rendered_revision != state.revision {
        let query = ui.get_search_text();
        let entries = visible_entries(
            state,
            &query,
            ui.get_catalog_filter(),
            ui.get_catalog_genre().as_str(),
        );
        let games = game_model(&entries, &state.catalog, &state.i18n, &state.settings);
        // Replacing a model on every revision clears the ScrollView position and
        // makes the list jump while a task progresses. The query and catalog
        // revision are the only inputs to this model, so repaint it only when
        // one of those actually changes.
        if ui.get_games().row_count() != games.row_count() {
            ui.set_games(games);
        } else {
            let current = ui.get_games();
            let changed = (0..current.row_count()).any(|index| {
                current
                    .row_data(index)
                    .zip(games.row_data(index))
                    .is_some_and(|(old, new)| {
                        old.app_id != new.app_id
                            || old.version != new.version
                            || old.name != new.name
                            || old.favorite != new.favorite
                            || old.badge != new.badge
                    })
            });
            if changed {
                ui.set_games(games);
            }
        }
        let tasks = task_model(state);
        let old_tasks = ui.get_tasks();
        if old_tasks.row_count() != tasks.row_count() {
            ui.set_tasks(tasks);
        } else {
            let changed = (0..old_tasks.row_count()).any(|index| {
                old_tasks
                    .row_data(index)
                    .zip(tasks.row_data(index))
                    .is_some_and(|(old, new)| {
                        old.id != new.id
                            || old.status != new.status
                            || old.progress != new.progress
                            || old.retryable != new.retryable
                            || old.removable != new.removable
                            || old.recovery_required != new.recovery_required
                            || old.recovery_can_complete != new.recovery_can_complete
                            || old.recovery_can_restore != new.recovery_can_restore
                            || old.recovery_can_discard != new.recovery_can_discard
                    })
            });
            if changed {
                ui.set_tasks(tasks);
            }
        }
        let pending = state.pending_recoveries.len();
        ui.set_recovery_hint(
            if pending == 0 {
                state.i18n.t("task.recovery_hint_ready").to_string()
            } else {
                state.i18n.format(
                    "task.recovery_hint_pending",
                    &[("count", &pending.to_string())],
                )
            }
            .into(),
        );
        // The version line under the selected title depends on cached builds, so
        // a finished lookup has to repaint it together with the list.
        update_version_labels(ui, state);
        ui.set_catalog_sources(catalog_source_model(state));
        *rendered_revision = state.revision;
    }
    ui.set_queue_paused(state.queue.queue_paused());
    let queue_state: slint::SharedString = if let Some(task) = state.queue.active_task() {
        state.i18n.task_status(task.status).into()
    } else if state.queue.next_queued().is_some() {
        state.i18n.t("status.queued").into()
    } else {
        state.i18n.t("task.no_active").into()
    };
    ui.set_queue_state(queue_state);
    if let Some(task) = state.queue.active_task() {
        ui.set_running(true);
        let status_text: slint::SharedString = state.i18n.task_status(task.status).into();
        ui.set_task_status(status_text);
        ui.set_progress_value(task.progress.percent.unwrap_or(0.0) / 100.0);
        let progress_text: slint::SharedString = task
            .progress
            .percent
            .map(|p| format!("{p:.1}%"))
            .unwrap_or_else(|| state.i18n.t("status.preparing").to_string())
            .into();
        ui.set_progress_text(progress_text);
        let mut metrics = format!(
            "{} / {}",
            format_bytes(task.progress.downloaded_bytes.unwrap_or(0)),
            task.progress
                .total_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "—".to_string())
        );
        if let Some(speed) = task.progress.speed_bytes_per_second {
            metrics.push_str(" · ");
            metrics.push_str(
                &state
                    .i18n
                    .format("task.speed", &[("speed", &format_bytes(speed))]),
            );
        }
        let metrics: slint::SharedString = metrics.into();
        ui.set_data_metrics(metrics);
    } else {
        ui.set_running(false);
        ui.set_task_status(state.i18n.t("task.waiting").into());
        ui.set_progress_value(0.0);
        let idle_progress: slint::SharedString = "0%".into();
        ui.set_progress_text(idle_progress);
        let idle_metrics: slint::SharedString = "0 B / —".into();
        ui.set_data_metrics(idle_metrics);
    }
    ui.set_log_lines(string_vec(log_lines));
    ui.set_can_start(state.can_start());
}

fn update_selection(ui: &MainWindow, state: &mut AppState) {
    if let Some(selection) = &state.selection {
        ui.set_selected_name(selection.name.clone().into());
        ui.set_selected_app_id(selection.id.clone().into());
        sync_login_mode(ui, selection.login_hint);
        ui.set_selected_login_hint(
            match selection.login_hint {
                LoginHint::Anonymous => state.i18n.t("task.anonymous"),
                LoginHint::Account => state.i18n.t("task.account"),
                LoginHint::Unknown => state.i18n.t("task.login_unknown"),
            }
            .into(),
        );
        ui.set_install_dir(selection.install_dir.display().to_string().into());
        ui.set_selected_note(
            state
                .catalog
                .find(selection.app_id)
                .and_then(|entry| entry.notes.as_deref())
                .unwrap_or_default()
                .into(),
        );
        // The offline seed never claims a verified Windows download, so the
        // operator has to see that this entry's anonymity is unconfirmed.
        let verified = state
            .catalog
            .find(selection.app_id)
            .is_some_and(|entry| entry.windows_verified);
        ui.set_selected_verified(
            state
                .i18n
                .t(if verified {
                    "catalog.verified"
                } else {
                    "catalog.unverified"
                })
                .into(),
        );
    }
    update_version_labels(ui, state);
    ui.set_can_start(state.can_start());
}

/// The catalog already knows whether this App accepts anonymous login. Leaving
/// the toggle on the previous game's mode is how a user ends up with a
/// "No subscription" failure they cannot explain. An unknown hint keeps
/// whatever the user chose, because the catalog has nothing better to offer.
fn sync_login_mode(ui: &MainWindow, hint: LoginHint) {
    match hint {
        LoginHint::Anonymous => ui.set_login_mode(0),
        LoginHint::Account => ui.set_login_mode(1),
        LoginHint::Unknown => {}
    }
}

/// Latest public build versus what SteamCMD already wrote into the target
/// directory. Both are display-only: the downloader never blocks on them.
fn update_version_labels(ui: &MainWindow, state: &AppState) {
    let Some(selection) = &state.selection else {
        return;
    };
    let latest = state.catalog.latest_build(selection.app_id);
    let latest_text = match latest {
        Some((build, time)) => match format_build_time(time) {
            Some(when) => state.i18n.format(
                "version.latest_at",
                &[("build", &build.to_string()), ("time", &when)],
            ),
            None => state
                .i18n
                .format("version.latest", &[("build", &build.to_string())]),
        },
        None => state.i18n.t("version.latest_unavailable").to_string(),
    };
    ui.set_selected_version(latest_text.into());

    let installed = crate::installer::installed_build_id(selection.app_id, &selection.install_dir);
    let installed_text = match (installed, latest) {
        (Some(build), Some((latest_build, _))) if latest_build > build => state
            .i18n
            .format("version.local_update", &[("build", &build.to_string())]),
        (Some(build), Some(_)) => state
            .i18n
            .format("version.local_current", &[("build", &build.to_string())]),
        (Some(build), None) => state
            .i18n
            .format("version.local", &[("build", &build.to_string())]),
        (None, _) => state.i18n.t("version.not_installed").to_string(),
    };
    ui.set_selected_installed(installed_text.into());

    // The source can name a Windows-only size, and separately a size for depots
    // it does not label by platform. Windows normally needs both, so the honest
    // figure is a range when both parts exist. With only the unlabelled part the
    // lower bound would read "0 B", which tells the operator nothing.
    let (size_text, size_note, size_disclaimer) =
        match state.catalog.download_size(selection.app_id) {
            Some((windows, shared)) => {
                let certain = windows.unwrap_or(0);
                let unlabelled = shared.unwrap_or(0);
                let text = if unlabelled == 0 {
                    state
                        .i18n
                        .format("size.exact", &[("size", &format_bytes(certain))])
                } else if certain == 0 {
                    state
                        .i18n
                        .format("size.shared_only", &[("size", &format_bytes(unlabelled))])
                } else {
                    state.i18n.format(
                        "size.range",
                        &[
                            ("min", &format_bytes(certain)),
                            ("max", &format_bytes(certain.saturating_add(unlabelled))),
                        ],
                    )
                };
                let note = if unlabelled > 0 && certain > 0 {
                    state
                        .i18n
                        .format("size.shared_note", &[("shared", &format_bytes(unlabelled))])
                } else {
                    String::new()
                };
                // A number on screen is read as a promise unless the line next to it
                // says otherwise, so the disclaimer travels with the figure.
                let disclaimer = state.i18n.t("size.disclaimer").to_string();
                (text, note, disclaimer)
            }
            None => (
                state.i18n.t("size.unknown").to_string(),
                String::new(),
                String::new(),
            ),
        };
    ui.set_selected_size(size_text.into());
    ui.set_selected_size_note(size_note.into());
    ui.set_selected_size_disclaimer(size_disclaimer.into());
}

fn apply_settings_from_ui(ui: &MainWindow, state: &mut AppState) -> Result<()> {
    let candidate = apply_settings_values(ui, &state.settings, &state.i18n)?;
    state.settings = candidate;
    set_dark(ui, &state.settings);
    Ok(())
}

fn sync_settings_controls(ui: &MainWindow, state: &AppState) {
    set_dark(ui, &state.settings);
    ui.set_theme_mode(match state.settings.theme {
        Theme::Dark => 1,
        Theme::Light => 2,
        Theme::System => 0,
    });
    ui.set_auto_update(state.settings.auto_update);
    ui.set_catalog_sources_auto(state.settings.catalog_sources_auto_check);
    ui.set_update_channel(match state.settings.update_channel {
        UpdateChannel::Preview => 1,
        UpdateChannel::Stable => 0,
    });
    ui.set_save_username(state.settings.save_username);
    ui.set_language_mode(if state.settings.language.starts_with("en") {
        1
    } else {
        0
    });
    ui.set_steamcmd_source(match state.settings.steamcmd_source {
        SteamCmdSource::Manual => 1,
        SteamCmdSource::Managed => 0,
    });
    ui.set_manual_steamcmd_path(
        state
            .settings
            .steamcmd_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_servers_root(
        state
            .settings
            .servers_root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_proxy_url(
        state
            .settings
            .proxy_url
            .as_deref()
            .unwrap_or_default()
            .into(),
    );
}

fn apply_settings_values(ui: &MainWindow, current: &Settings, i18n: &I18n) -> Result<Settings> {
    let mut settings = current.clone();
    settings.auto_update = ui.get_auto_update();
    settings.catalog_sources_auto_check = ui.get_catalog_sources_auto();
    settings.update_channel = match ui.get_update_channel() {
        1 => UpdateChannel::Preview,
        _ => UpdateChannel::Stable,
    };
    settings.save_username = ui.get_save_username();
    let theme = match ui.get_theme_mode() {
        1 => Theme::Dark,
        2 => Theme::Light,
        _ => Theme::System,
    };
    settings.theme = theme;
    settings.language = match ui.get_language_mode() {
        1 => "en-US".to_string(),
        _ => "zh-CN".to_string(),
    };
    settings.steamcmd_source = match ui.get_steamcmd_source() {
        1 => SteamCmdSource::Manual,
        _ => SteamCmdSource::Managed,
    };
    let manual_path = ui.get_manual_steamcmd_path().to_string();
    let manual_path = manual_path.trim();
    settings.steamcmd_path = (!manual_path.is_empty()).then(|| PathBuf::from(manual_path));
    validate_manual_steamcmd(&settings, i18n)?;
    let servers_root = ui.get_servers_root().to_string();
    let servers_root = servers_root.trim();
    settings.servers_root = if servers_root.is_empty() {
        None
    } else {
        let path = PathBuf::from(servers_root);
        if !path.is_absolute() {
            bail!(i18n.format("settings.error.root_absolute", &[("path", servers_root)],));
        }
        Some(path)
    };
    let proxy_url = ui.get_proxy_url().to_string();
    settings.proxy_url = if proxy_url.trim().is_empty() {
        None
    } else {
        let value = proxy_url.trim();
        validate_proxy_url(value).map_err(|error| {
            anyhow::anyhow!(
                "{}",
                i18n.format(
                    "settings.error.proxy_invalid",
                    &[("detail", &error.to_string())]
                )
            )
        })?;
        Some(value.to_string())
    };
    Ok(settings)
}

fn validate_manual_steamcmd(settings: &Settings, i18n: &I18n) -> Result<()> {
    if settings.steamcmd_source == SteamCmdSource::Manual {
        let Some(path) = settings.steamcmd_path.as_ref() else {
            bail!(i18n.t("settings.error.manual_path_required").to_string());
        };
        let path_text = path.display().to_string();
        if !path.is_absolute() {
            bail!(i18n.format(
                "settings.error.manual_path_absolute",
                &[("path", &path_text)],
            ));
        }
        if !path.is_file() {
            bail!(i18n.format(
                "settings.error.manual_path_missing",
                &[("path", &path_text)],
            ));
        }
    }
    Ok(())
}

/// Collapse a failed update check into one short, human-readable line.
///
/// The GitHub API returns a JSON body on error; pasting it into the UI helper
/// label produces a wall of braces that pushes the real cause off-screen. The
/// message is reduced to its first line and truncated.
fn summarize_update_error(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("update check failed");
    let cleaned: String = first_line
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut text = cleaned.trim().to_string();
    const LIMIT: usize = 120;
    if text.chars().count() > LIMIT {
        text = text.chars().take(LIMIT).collect::<String>();
        text.push('…');
    }
    if text.is_empty() {
        "update check failed".into()
    } else {
        text
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / 1073741824.0)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / 1048576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Open a folder through the shell and turn a refusal into an in-app notice.
///
/// The previous implementation spawned `explorer.exe` with `CreateProcess`.
/// A process started that way has to bring up the whole shell on its own; when
/// that initialisation fails Windows raises a modal
/// `explorer.exe - Application Error (0xc0000142)` above the window and every
/// "打开 / 打开所在目录 / 选择" button appears broken. The shell-mediated call
/// either succeeds through the shell that is already running or returns an error
/// code that is shown in the notice line, where the operator can read it.
fn open_path(ui: &MainWindow, i18n: &I18n, path: &std::path::Path) {
    if let Err(error) = shell::open_folder(path) {
        tracing::warn!(
            path = %path.display(),
            %error,
            context = %shell::context(),
            "shell open refused"
        );
        report_open_failure(ui, i18n, &error.to_string(), path);
    }
}

/// Report a refused open with the path in hand.
///
/// `ERROR_ACCESS_DENIED` from `ShellExecuteEx` says nothing about *which* path
/// was meant and nothing about the host that refused it, so the notice carries
/// the path, copies it for pasting into an editor, and the log line carries the
/// process context (`shell::context`).
fn report_open_failure(ui: &MainWindow, i18n: &I18n, error: &str, path: &std::path::Path) {
    let copied = shell::copy_text(&path.display().to_string());
    let message = if copied {
        i18n.format(
            "notice.open_failed_copied",
            &[("error", error), ("path", &path.display().to_string())],
        )
    } else {
        i18n.format(
            "notice.open_failed",
            &[("error", error), ("path", &path.display().to_string())],
        )
    };
    ui.set_notice(message.clone().into());
    ui.set_settings_hint(message.into());
}

/// "查看日志" opens the log file itself, with the folder only as a fallback.
///
/// Opening the folder made the button depend on the shell twice over: the
/// shell had to accept the request *and* had to have a folder handler. The file
/// has a handler that does not need the shell at all (`shell::open_file` falls
/// back to notepad), so the log stays reachable from a restricted session.
fn open_logs(ui: &MainWindow, i18n: &I18n, logs_dir: &std::path::Path) {
    let app_log = logs_dir.join("app.log");
    let mut first_failure = None;
    if app_log.is_file() {
        match shell::open_file(&app_log) {
            Ok(()) => {
                ui.set_notice(
                    i18n.format(
                        "notice.log_opened",
                        &[("path", &app_log.display().to_string())],
                    )
                    .into(),
                );
                return;
            }
            Err(error) => {
                tracing::warn!(path = %app_log.display(), %error, "log open refused");
                first_failure = Some(error.to_string());
            }
        }
    }
    match shell::open_folder(logs_dir) {
        Ok(()) => ui.set_notice(
            i18n.format(
                "notice.log_dir_opened",
                &[("path", &logs_dir.display().to_string())],
            )
            .into(),
        ),
        Err(error) => {
            tracing::warn!(
                path = %logs_dir.display(),
                %error,
                context = %shell::context(),
                "log folder open refused"
            );
            let combined = match first_failure {
                Some(first) => format!("{first}；{error}"),
                None => error.to_string(),
            };
            let subject = if app_log.is_file() {
                app_log.as_path()
            } else {
                logs_dir
            };
            report_open_failure(ui, i18n, &combined, subject);
        }
    }
}

/// Application log: one rolling file under `data/logs`, no console noise in the
/// release GUI build. `RUST_LOG` still overrides the default level. The writer is
/// bounded and redacts, exactly like task logs, so a long-running session cannot
/// grow the file without limit or leak a token into it.
fn init_logging(paths: &DataPaths) {
    let log_dir = paths.logs_dir();
    if std::fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    struct AppLogWriter {
        inner: Mutex<TaskLogWriter>,
    }
    impl std::io::Write for AppLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| std::io::Error::other("app log lock poisoned"))?;
            guard.write_bytes(buf)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let Ok(writer) = TaskLogWriter::create(&log_dir, "app") else {
        return;
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(AppLogWriter {
            inner: Mutex::new(writer),
        }))
        .try_init();
}

pub fn run() -> Result<()> {
    let current_exe = std::env::current_exe()?;
    let paths = DataPaths::from_executable(current_exe.clone());
    let fresh_install = !paths.settings_file().exists();
    let expired_logs = cleanup_old_logs(&paths.logs_dir(), TASK_LOG_RETENTION).unwrap_or(0);
    init_logging(&paths);
    tracing::info!(version = VERSION, "application starting");
    if expired_logs > 0 {
        tracing::info!(count = expired_logs, "removed expired task logs");
    }
    // A successful update leaves its helper's old image next to the program
    // file; only a launch without that process can delete it.
    let removed_backups = current_exe
        .parent()
        .zip(current_exe.file_name().and_then(|name| name.to_str()))
        .map(|(dir, name)| crate::updater::cleanup_stale_backups(dir, name))
        .unwrap_or(0);
    if removed_backups > 0 {
        tracing::info!(count = removed_backups, "removed stale update backups");
    }
    let session_store = crate::updater::SessionStore::new(&paths.data_dir());
    let previous_session = match session_store.load() {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(%error, "failed to read the previous update session");
            None
        }
    };
    let active_update = previous_session
        .as_ref()
        .filter(|session| {
            matches!(
                session.phase,
                crate::updater::UpdatePhase::Downloading
                    | crate::updater::UpdatePhase::Verifying
                    | crate::updater::UpdatePhase::WaitingForExit
                    | crate::updater::UpdatePhase::BackingUp
                    | crate::updater::UpdatePhase::Replacing
                    | crate::updater::UpdatePhase::HealthChecking
                    | crate::updater::UpdatePhase::RollingBack
            )
        })
        .map(|session| session.new_exe.as_path());
    let expired_updates = crate::updater::cleanup_old_update_downloads(
        &paths.updates_dir(),
        Duration::from_secs(7 * 24 * 60 * 60),
        active_update,
    );
    if expired_updates > 0 {
        tracing::info!(count = expired_updates, "removed old update downloads");
    }
    let mut state = AppState::initialize(paths.clone())?;
    if fresh_install {
        state.settings.setup_complete = false;
    }
    let ui = MainWindow::new()?;
    let (window_width, window_height) = state.settings.normalized_window_size();
    ui.window()
        .set_size(slint::LogicalSize::new(window_width, window_height));
    // The update helper replaced this executable and is waiting for proof that
    // the new build really starts. The marker is written only after the window
    // exists, so a build that cannot create its UI is still rolled back.
    let mut startup_update_feedback = None;
    if let Some(mut session) = previous_session {
        match session.phase {
            crate::updater::UpdatePhase::HealthChecking => {
                if let Err(error) =
                    crate::updater::mark_ready(&paths.updater_dir().join("update-session.json"))
                {
                    tracing::warn!(%error, "failed to write the update ready marker");
                }
            }
            crate::updater::UpdatePhase::Completed
            | crate::updater::UpdatePhase::RolledBack
            | crate::updater::UpdatePhase::Failed
                if !session.result_reported =>
            {
                startup_update_feedback = update_session_feedback(&state.i18n, &session);
                session.result_reported = true;
                session.touch();
                if let Err(error) = session_store.save(&session) {
                    tracing::warn!(%error, "failed to acknowledge the update result");
                }
            }
            _ => {}
        }
    }
    ui.set_version(VERSION.into());
    sync_settings_controls(&ui, &state);
    ui.set_labels(localized_text(&state.i18n));
    ui.set_notice(state.i18n.t("notice.ready_to_choose").into());
    ui.set_updater_state(state.i18n.t("status.not_checked").into());
    ui.set_page(state.settings.last_page.min(2));
    ui.set_catalog_filter(state.settings.last_catalog_filter.clamp(0, 2));
    // 两行分类各自绑自己的数组：Slint 里 visible:false 的元素仍占布局
    // 空间，用一个数组按下标分行会把第二行整体挤到隐藏标签之后。
    let genres: Vec<slint::SharedString> = state
        .catalog
        .genres()
        .into_iter()
        .map(slint::SharedString::from)
        .collect();
    let (first, second) = genres.split_at(genres.len().div_ceil(2));
    ui.set_catalog_genres(genres.as_slice().into());
    ui.set_catalog_genres_first(first.into());
    ui.set_catalog_genres_second(second.into());
    ui.set_setup_open(!state.settings.setup_complete);
    ui.set_setup_step(0);
    ui.set_setup_source_valid(
        state.settings.steamcmd_source != SteamCmdSource::Manual
            || state
                .settings
                .steamcmd_path
                .as_ref()
                .is_some_and(|path| path.is_file()),
    );
    ui.set_setup_directory_valid(
        state
            .settings
            .servers_root
            .as_ref()
            .is_none_or(|path| path.is_absolute()),
    );
    let saved_credentials = state.credential_store.load().ok().flatten();
    ui.set_save_password(
        saved_credentials
            .as_ref()
            .is_some_and(|item| !item.password.is_empty()),
    );
    if let Some(credentials) = &saved_credentials {
        ui.set_username(credentials.username.clone().into());
    }
    let (command_tx, command_rx) = mpsc::channel::<Command>();
    let (event_tx, event_rx) = mpsc::channel::<BackendEvent>();
    let log_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let initial_tray_labels = tray_labels(&state.i18n);
    let state_arc = Arc::new(Mutex::new(state));
    let (tray_runtime, tray_events) = match TrayRuntime::spawn(initial_tray_labels) {
        Ok((runtime, events)) => (Some(runtime), Some(events)),
        Err(error) => {
            tracing::warn!(%error, "native tray icon is unavailable");
            (None, None)
        }
    };
    let tray_handle = tray_runtime.as_ref().map(TrayRuntime::handle);

    let weak = ui.as_weak();
    let state = state_arc.clone();
    let logs = log_lines.clone();
    let revision = Arc::new(Mutex::new(u64::MAX));
    let events = event_tx.clone();
    // The native window is created lazily on first show; the icon must be pushed
    // afterwards, so it is applied on the first timer tick.
    let icon_pending = Arc::new(AtomicBool::new(true));
    let startup_state_pending = Arc::new(AtomicBool::new(true));
    let icon_flag = icon_pending.clone();
    let startup_flag = startup_state_pending.clone();
    let tray_command_tx = command_tx.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(80),
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(events) = &tray_events {
                while let Ok(event) = events.try_recv() {
                    match event {
                        TrayEvent::Show => {
                            ui.window().set_minimized(false);
                            if let Err(error) = ui.window().show() {
                                tracing::warn!(%error, "failed to restore the window from the tray");
                            }
                            if let Ok(state) = state.lock() {
                                ui.set_notice(state.i18n.t("notice.window_restored").into());
                            }
                        }
                        TrayEvent::Quit => {
                            request_quit(&state, &tray_command_tx);
                            return;
                        }
                    }
                }
            }
            if icon_flag.swap(false, Ordering::AcqRel) {
                apply_window_icons();
            }
            if startup_flag.swap(false, Ordering::AcqRel) {
                if let Ok(state) = state.lock() {
                    if state.settings.window_maximized {
                        ui.window().set_maximized(true);
                    }
                }
            }
            while let Ok(event) = event_rx.try_recv() {
                let Ok(mut state) = state.lock() else { break };
                match event {
                    BackendEvent::Line { id, text } => {
                        // The status band shows the running task, so only its
                        // own output belongs there; a stale line from a finished
                        // task stays in that task's log file.
                        let belongs = state.queue.active_task().is_none_or(|task| task.id == id);
                        if belongs {
                            if let Ok(mut lines) = logs.lock() {
                                push_ui_log(&mut lines, &text);
                            }
                        }
                    }
                    BackendEvent::Stage { id, status } => {
                        // Stage notifications are advisory and bound to one task.
                        // A late stage from a finished task must not mutate the
                        // task that is currently running.
                        if state.queue.active_task().is_some_and(|task| task.id == id) {
                            let _ = state.queue.transition(&id, status, now_seconds());
                            state.touch();
                        }
                    }
                    BackendEvent::Progress { id, progress } => {
                        if state.queue.active_task().is_some_and(|task| task.id == id) {
                            if let Err(error) =
                                state.queue.update_progress(&id, progress, now_seconds())
                            {
                                let _ = events.send(BackendEvent::Notice {
                                    message: format!("{error:#}"),
                                    error: true,
                                });
                            }
                            state.touch();
                        }
                    }
                    BackendEvent::Finished {
                        id,
                        status,
                        error,
                        anonymous_rejected,
                    } => {
                        // The raw chain reads "anonymous login rejected" and
                        // tells the user nothing about what to do next. Replace
                        // it with the one action that can make this App
                        // downloadable, both on the notice line and on the task row.
                        let error = if anonymous_rejected {
                            Some(state.i18n.t("error.anonymous_rejected").to_string())
                        } else {
                            error
                        };
                        if let Err(failure) =
                            state.finish(&id, status, error.as_deref(), &events)
                        {
                            let _ = events.send(BackendEvent::Notice {
                                message: format!("{failure:#}"),
                                error: true,
                            });
                        }
                        if let Some(error) = error.clone() {
                            ui.set_notice(error.into());
                        }
                        if state.pending_update_after_tasks
                            && state.queue.active_task().is_none()
                        {
                            let _ = events.send(BackendEvent::UpdateInstallReady);
                        }
                    }
                    BackendEvent::Notice { message, error } => {
                        ui.set_notice(message.into());
                        let status = if error {
                            state.i18n.t("notice.operation_failed")
                        } else {
                            state.i18n.t("notice.ready")
                        };
                        ui.set_task_status(status.into());
                    }
                    BackendEvent::RecoveryFinished { title, message } => {
                        ui.set_feedback_title(title.into());
                        ui.set_feedback_message(message.clone().into());
                        ui.set_feedback_open(true);
                        ui.set_notice(message.into());
                        ui.set_task_status(state.i18n.t("notice.ready").into());
                    }
                    BackendEvent::VersionInfo(info) => {
                        if state.catalog.cache_app_info(&info, now_seconds()) {
                            state.touch();
                        }
                    }
                    BackendEvent::VersionsFinished { fetched, failed } => {
                        // Persist once per sweep: one write instead of one per app,
                        // and a failed write must not lose the in-memory values.
                        if fetched > 0 {
                            let text = if let Err(error) = state.catalog.save(&state.paths) {
                                tracing::warn!(%error, "failed to persist the version cache");
                                state.i18n.format(
                                    "notice.versions_not_saved",
                                    &[("detail", &error.to_string())],
                                )
                            } else if failed == 0 {
                                state.i18n.format(
                                    "notice.versions_updated",
                                    &[("count", &fetched.to_string())],
                                )
                            } else {
                                state.i18n.format(
                                    "notice.versions_partial",
                                    &[
                                        ("fetched", &fetched.to_string()),
                                        ("failed", &failed.to_string()),
                                    ],
                                )
                            };
                            ui.set_notice(text.into());
                        } else if failed > 0 {
                            ui.set_notice(state.i18n.t("notice.versions_unavailable").into());
                        }
                        state.touch();
                    }
                    BackendEvent::CatalogSourceUpdated { id, outcome } => {
                        let path = state.paths.catalog_file();
                        let name = state
                            .catalog
                            .source_by_id(&id)
                            .map(|source| source.display_name().to_owned())
                            .unwrap_or_else(|| id.clone());
                        match outcome {
                            Ok(update) => {
                                let modified = update.entries.is_some();
                                let result = match update.entries {
                                    Some(entries) => state.catalog.apply_source_entries(
                                        &id,
                                        entries,
                                        update.etag,
                                        update.last_modified,
                                        update.fetched_at,
                                        &path,
                                    ),
                                    None => state
                                        .catalog
                                        .note_source_unchanged(&id, update.fetched_at, &path)
                                        .map(|_| 0),
                                };
                                match result {
                                    Ok(count) => {
                                        let text = if modified {
                                            state.i18n.format(
                                                "catalog.source.notice.refreshed",
                                                &[
                                                    ("name", &name),
                                                    ("count", &count.to_string()),
                                                ],
                                            )
                                        } else {
                                            state.i18n.format(
                                                "catalog.source.notice.unchanged",
                                                &[("name", &name)],
                                            )
                                        };
                                        ui.set_notice(text.into());
                                    }
                                    // The source was removed while its fetch was
                                    // in flight; there is nothing left to update.
                                    Err(CatalogError::SourceNotFound(_)) => {}
                                    Err(error) => {
                                        tracing::warn!(%error, "failed to store a catalog source update");
                                        ui.set_notice(
                                            state
                                                .i18n
                                                .format(
                                                    "catalog.source.notice.save_failed",
                                                    &[("detail", &error.to_string())],
                                                )
                                                .into(),
                                        );
                                    }
                                }
                            }
                            Err(error) => {
                                if state.catalog.source_by_id(&id).is_none() {
                                    state.touch();
                                    continue;
                                }
                                let _ = state
                                    .catalog
                                    .record_source_error(&id, &error.detail, &path);
                                let kind_key = match error.kind {
                                    SourceErrorKind::Network => "catalog.source.error.network",
                                    SourceErrorKind::Json => "catalog.source.error.json",
                                    SourceErrorKind::Validation => {
                                        "catalog.source.error.validation"
                                    }
                                };
                                let base =
                                    state.i18n.format(kind_key, &[("detail", &error.detail)]);
                                let text = state
                                    .i18n
                                    .format("catalog.source.error.kept", &[("message", &base)]);
                                ui.set_notice(text.into());
                            }
                        }
                        state.touch();
                    }
                    BackendEvent::UpdateChecking => {
                        ui.set_update_checking(true);
                        ui.set_update_downloading(false);
                        ui.set_update_paused(false);
                        ui.set_updater_progress(0.0);
                        ui.set_updater_state(state.i18n.t("update.checking").into());
                    }
                    BackendEvent::UpdateAvailable { version } => {
                        let current = format!("v{VERSION}");
                        let text = state.i18n.format(
                            "update.available",
                            &[("version", &version), ("current", &current)],
                        );
                        ui.set_update_checking(false);
                        ui.set_update_available(true);
                        ui.set_update_version(version.into());
                        ui.set_updater_progress(0.0);
                        ui.set_updater_state(text.as_str().into());
                        ui.set_notice(text.into());
                    }
                    BackendEvent::UpToDate { version } => {
                        let text = state
                            .i18n
                            .format("update.up_to_date", &[("version", &version)]);
                        ui.set_update_checking(false);
                        ui.set_update_available(false);
                        ui.set_updater_progress(0.0);
                        ui.set_updater_state(text.as_str().into());
                    }
                    BackendEvent::UpdateDownloading => {
                        ui.set_update_checking(false);
                        ui.set_update_downloading(true);
                        ui.set_update_paused(false);
                        ui.set_updater_state(state.i18n.t("update.downloading").into());
                    }
                    BackendEvent::UpdateVerifying => {
                        ui.set_update_downloading(false);
                        ui.set_update_paused(false);
                        ui.set_updater_state(state.i18n.t("update.verifying").into());
                    }
                    BackendEvent::UpdatePaused { downloaded, total } => {
                        let percent = total
                            .filter(|total| *total > 0)
                            .map(|total| downloaded as f32 / total as f32)
                            .unwrap_or(0.0);
                        ui.set_updater_progress(percent);
                        let text = match total {
                            Some(total) if total > 0 => format!(
                                "{} · {:.0}% · {} / {}",
                                state.i18n.t("update.paused"),
                                percent * 100.0,
                                format_bytes(downloaded),
                                format_bytes(total)
                            ),
                            _ => format!(
                                "{} · {}",
                                state.i18n.t("update.paused"),
                                format_bytes(downloaded)
                            ),
                        };
                        ui.set_updater_state(text.into());
                        ui.set_update_downloading(false);
                        ui.set_update_paused(true);
                    }
                    BackendEvent::UpdateProgress { downloaded, total } => {
                        let percent = total
                            .filter(|total| *total > 0)
                            .map(|total| downloaded as f32 / total as f32)
                            .unwrap_or(0.0);
                        ui.set_updater_progress(percent);
                        let text = match total {
                            Some(total) => format!(
                                "{:.0}% · {} / {}",
                                percent * 100.0,
                                format_bytes(downloaded),
                                format_bytes(total)
                            ),
                            None => format!(
                                "{} · {}",
                                state.i18n.t("update.downloading"),
                                format_bytes(downloaded)
                            ),
                        };
                        ui.set_updater_state(text.into());
                    }
                    BackendEvent::UpdateCheckFailed(message) => {
                        // Keep the status bar untouched: the operator did not ask
                        // for this check when auto-update fired at startup.
                        ui.set_updater_progress(0.0);
                        ui.set_updater_state(message.into());
                        ui.set_update_checking(false);
                        ui.set_update_downloading(false);
                        ui.set_update_paused(false);
                    }
                    BackendEvent::UpdateReady {
                        version,
                        path,
                        session_path,
                    } => {
                        let text = state.i18n.format(
                            "notice.update_ready",
                            &[("version", &version), ("path", &path.display().to_string())],
                        );
                        ui.set_updater_progress(1.0);
                        ui.set_updater_state(text.as_str().into());
                        ui.set_notice(text.into());
                        // Keep the verified asset staged. The helper is started
                        // only when the operator confirms the exit: otherwise its
                        // bounded wait for this PID would expire during normal use.
                        state.staged_update = Some(session_path);
                        state.pending_update_after_tasks = false;
                        state.touch();
                        ui.set_update_checking(false);
                        ui.set_update_available(false);
                        ui.set_update_downloading(false);
                        ui.set_update_paused(false);
                        ui.set_update_ready(true);
                    }
                    BackendEvent::UpdateInstallReady => {
                        if state.pending_update_after_tasks
                            && state.queue.active_task().is_none()
                        {
                            match spawn_staged_update(&state) {
                                Ok(()) => {
                                    state.pending_update_after_tasks = false;
                                    state.stop.store(true, Ordering::Release);
                                    drop(state);
                                    let _ = slint::quit_event_loop();
                                    return;
                                }
                                Err(error) => {
                                    state.pending_update_after_tasks = false;
                                    ui.set_notice(
                                        redact(&format!("update helper failed: {error}")).into(),
                                    );
                                }
                            }
                        }
                    }
                    BackendEvent::UpdateCheckSettled => {
                        state.update_check_in_flight = false;
                        state.update_download_gate = None;
                    }
                    BackendEvent::ProxyTested { message } => {
                        let title = state.i18n.t("proxy.test_title").to_string();
                        ui.set_feedback_title(title.into());
                        ui.set_feedback_message(message.into());
                        ui.set_feedback_open(true);
                        ui.set_proxy_testing(false);
                    }
                    BackendEvent::SteamConflict => {
                        ui.set_steam_conflict_open(true);
                    }
                }
            }
            let lines = logs.lock().map(|lines| lines.clone()).unwrap_or_default();
            if let Ok(mut state) = state.lock() {
                let now = now_seconds();
                let active_progress = state.queue.active_task().map(|task| {
                    (
                        task.id.clone(),
                        task.progress
                            .last_progress_at
                            .or(task.started_at)
                            .unwrap_or(now),
                    )
                });
                if let Some((task_id, anchor)) = active_progress {
                    if state
                        .stall_warning
                        .as_ref()
                        .is_some_and(|(known_id, known_anchor)| {
                            known_id != &task_id || *known_anchor != anchor
                        })
                    {
                        state.stall_warning = None;
                    }
                    if now.saturating_sub(anchor) >= 10 * 60
                        && state.stall_warning.is_none()
                    {
                        ui.set_notice(state.i18n.t("notice.stall_warning").into());
                        state.stall_warning = Some((task_id, anchor));
                    }
                } else {
                    state.stall_warning = None;
                }
                refresh(
                    &ui,
                    &state,
                    &lines,
                    &mut revision
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
            }
        },
    );

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_select_game(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let query = ui.get_search_text().to_string();
        let entries = visible_entries(
            &state,
            &query,
            ui.get_catalog_filter(),
            ui.get_catalog_genre().as_str(),
        )
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
        if let Some(entry) = entries.get(index as usize) {
            state.selection = Some(state.selection_for(entry));
            state.settings.last_selected_app_id = Some(entry.app_id);
            let _ = state.persist_settings();
            update_selection(&ui, &mut state);
        }
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_manual_app_id_changed(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let Ok(app_id) = text.trim().parse::<u32>() else {
            return;
        };
        if app_id == 0 {
            return;
        }
        state.selection = Some(Selection {
            id: app_id.to_string(),
            name: format!("App {app_id}"),
            app_id,
            login_hint: LoginHint::Unknown,
            install_dir: state
                .settings
                .servers_root(&state.paths)
                .join(format!("App-{app_id}")),
        });
        state.settings.last_selected_app_id = Some(app_id);
        let _ = state.persist_settings();
        state.touch();
        // A hand-typed App ID has no catalog hint, so anonymous is the only
        // mode that can be tried without the user typing credentials first.
        ui.set_login_mode(0);
        update_selection(&ui, &mut state);
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tx = command_tx.clone();
    ui.on_nav(move |page| {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_page(page);
        if let Ok(mut state) = state.lock() {
            state.settings.last_page = page.clamp(0, 2);
            state.touch();
        }
        let _ = tx.send(Command::PersistSettings);
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_search_changed(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let filter = ui.get_catalog_filter();
        if state.settings.last_catalog_filter != filter {
            state.settings.last_catalog_filter = filter;
            let _ = state.persist_settings();
        }
        let genre = ui.get_catalog_genre();
        let entries = visible_entries(&state, &ui.get_search_text(), filter, genre.as_str());
        ui.set_games(game_model(
            &entries,
            &state.catalog,
            &state.i18n,
            &state.settings,
        ));
        state.touch();
        ui.set_can_start(state.can_start());
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_genre_selected(move |genre| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        // A custom entry has no genre, so a stale selection must not survive a
        // catalog reload that removed the last entry of that genre.
        let genre = genre.to_string();
        ui.set_catalog_genre(genre.clone().into());
        let entries = visible_entries(
            &state,
            &ui.get_search_text(),
            ui.get_catalog_filter(),
            &genre,
        );
        ui.set_games(game_model(
            &entries,
            &state.catalog,
            &state.i18n,
            &state.settings,
        ));
        state.touch();
        ui.set_can_start(state.can_start());
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_toggle_favorite(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let query = ui.get_search_text().to_string();
        let filter = ui.get_catalog_filter();
        let genre = ui.get_catalog_genre();
        let app_id = visible_entries(&state, &query, filter, genre.as_str())
            .get(index as usize)
            .map(|entry| entry.app_id);
        let Some(app_id) = app_id else { return };
        if state.settings_read_only {
            let message = state.i18n.t("settings.read_only").to_string();
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.into());
            return;
        }

        let mut settings = state.settings.clone();
        if !settings.favorites.remove(&app_id) {
            settings.favorites.insert(app_id);
        }
        if let Err(error) = state.commit_settings(settings) {
            ui.set_notice(
                state
                    .i18n
                    .format(
                        "notice.favorite_save_failed",
                        &[("detail", &error.to_string())],
                    )
                    .into(),
            );
            return;
        }
        state.touch();
        let entries = visible_entries(&state, &query, filter, genre.as_str());
        ui.set_games(game_model(
            &entries,
            &state.catalog,
            &state.i18n,
            &state.settings,
        ));
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tx = command_tx.clone();
    ui.on_start_download(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(state) = state.lock() else { return };
        // The button is also guarded by `enabled`, but a double click or a stale
        // frame can still deliver the callback; re-check here so one App never
        // produces two queued tasks.
        if !state.can_start() {
            ui.set_notice(state.i18n.t("error.duplicate_task").into());
            return;
        }
        let Some(mut selection) = state.selection.clone() else {
            ui.set_notice(state.i18n.t("catalog.empty").into());
            return;
        };
        if selection.app_id == 0 {
            let Ok(app_id) = ui.get_selected_app_id().parse::<u32>() else {
                ui.set_notice(state.i18n.t("error.invalid_app_id").into());
                return;
            };
            selection.app_id = app_id;
            selection.name = format!("App {app_id}");
            selection.install_dir = state
                .settings
                .servers_root(&state.paths)
                .join(format!("App-{app_id}"));
        }
        let install_text = ui.get_install_dir().to_string();
        if install_text.trim().is_empty() {
            ui.set_notice(state.i18n.t("error.invalid_install_dir").into());
            return;
        }
        selection.install_dir = PathBuf::from(install_text.trim());
        let anonymous = ui.get_login_mode() == 0;
        let options = TaskOptions {
            login_mode: if anonymous { "anonymous" } else { "account" }.into(),
            username: (!anonymous)
                .then(|| ui.get_username().to_string().trim().to_string())
                .filter(|value| !value.is_empty()),
            beta_branch: Some(ui.get_beta_branch().to_string().trim().to_string())
                .filter(|value| !value.is_empty()),
            anonymous,
            ..Default::default()
        };
        let kind = if selection.install_dir.exists() {
            TaskKind::Update
        } else {
            TaskKind::Install
        };
        let command = Command::Start {
            // A UUID cannot collide when two starts land in the same millisecond.
            id: format!("{}-{}", selection.app_id, uuid::Uuid::new_v4()),
            app_id: selection.app_id,
            name: selection.name,
            install_dir: selection.install_dir,
            kind,
            options: Box::new(options),
            password: ui.get_password().to_string(),
            beta_password: ui.get_beta_password().to_string(),
            guard_code: ui.get_steam_guard().to_string(),
        };
        if let Err(error) = tx.send(command) {
            ui.set_notice(format!("{error:#}").into());
        }
    });

    let tx = command_tx.clone();
    ui.on_stop_download(move || {
        let _ = tx.send(Command::Stop);
    });
    let tx = command_tx.clone();
    ui.on_toggle_queue(move || {
        // The command worker owns queue persistence; toggling here as well would
        // write the file twice and could leave the UI and the queue disagreeing
        // when the first write fails.
        let _ = tx.send(Command::ToggleQueue);
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    ui.on_remove_task(move |index| {
        let Ok(state) = state.lock() else { return };
        if let Some(task) = state.queue.tasks().get(index as usize) {
            if (task.status == TaskStatus::Queued || task.status.is_terminal())
                && state.recovery_for_task(task).is_none()
            {
                let _ = tx.send(Command::Remove(task.id.clone()));
            }
        }
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    let weak = ui.as_weak();
    ui.on_retry_task(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(state) = state.lock() else { return };
        let Some(task) = state.queue.tasks().get(index as usize) else {
            return;
        };
        if task.recovery_required {
            ui.set_recovery_hint(state.i18n.t("recovery.retry_blocked").into());
            return;
        }
        if task.status.is_terminal() && task.status != TaskStatus::Completed {
            let _ = tx.send(Command::Retry(task.id.clone()));
        }
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    let weak = ui.as_weak();
    ui.on_recover_task(move |index, action| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(state) = state.lock() else { return };
        let Some(task) = state.queue.tasks().get(index as usize) else {
            return;
        };
        if !task.recovery_required {
            ui.set_recovery_hint(state.i18n.t("recovery.not_needed").into());
            return;
        }
        let recovery_action = match action {
            0 => RecoveryAction::CompleteSwitch,
            1 => RecoveryAction::RestorePrevious,
            2 => RecoveryAction::DiscardStaging,
            _ => return,
        };
        // The panel only offers actions the journal can still honour, but the
        // disk can change between opening it and confirming.
        if let Some(recovery) = state.recovery_for_task(task) {
            if !recovery.available_actions().supports(recovery_action) {
                ui.set_recovery_hint(
                    state
                        .i18n
                        .t(match recovery_action {
                            RecoveryAction::CompleteSwitch => "recovery.unavailable_complete",
                            RecoveryAction::RestorePrevious => "recovery.unavailable_restore",
                            _ => "recovery.unavailable_discard",
                        })
                        .into(),
                );
                return;
            }
        }
        let _ = tx.send(Command::Recover {
            id: task.id.clone(),
            action: recovery_action,
        });
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_open_recovery(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(state) = state.lock() else { return };
        let Some(task) = state.queue.tasks().get(index as usize) else {
            return;
        };
        let Some(recovery) = state.recovery_for_task(task) else {
            ui.set_recovery_hint(state.i18n.t("recovery.not_needed").into());
            return;
        };
        let options = recovery.available_actions();
        // The recommended action is pre-selected but never auto-applied: the
        // operator still has to confirm an irreversible choice. When the
        // recommendation is no longer possible on disk, fall back to the first
        // action that is; with none left the confirm button stays disabled.
        let recommended = recovery.recommended_action();
        let recommended_index = match recommended {
            RecoveryAction::CompleteSwitch => 0,
            RecoveryAction::RestorePrevious | RecoveryAction::KeepPrevious => 1,
            RecoveryAction::DiscardStaging => 2,
        };
        let choice = if options.supports(recommended) {
            match recommended {
                RecoveryAction::CompleteSwitch => 0,
                RecoveryAction::RestorePrevious | RecoveryAction::KeepPrevious => 1,
                RecoveryAction::DiscardStaging => 2,
            }
        } else if options.complete_switch {
            0
        } else if options.restore_previous {
            1
        } else if options.discard_staging {
            2
        } else {
            -1
        };
        ui.set_recovery_task_index(index);
        ui.set_recovery_task_name(task.name.clone().into());
        ui.set_recovery_task_dir(task.install_dir.display().to_string().into());
        ui.set_recovery_choice(choice);
        ui.set_recovery_recommended_index(recommended_index);
        ui.set_recovery_can_complete(options.complete_switch);
        ui.set_recovery_can_restore(options.restore_previous);
        ui.set_recovery_can_discard(options.discard_staging);
        ui.set_recovery_hover_choice(-1);
        ui.set_recovery_open(true);
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_open_task_log(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(state) = state.lock() else { return };
        let Some(task) = state.queue.tasks().get(index as usize) else {
            return;
        };
        if !task.log_path.is_file() {
            ui.set_notice(state.i18n.t("task.no_logs").into());
            return;
        }
        if let Err(error) = shell::open_file(&task.log_path) {
            report_open_failure(&ui, &state.i18n, &error.to_string(), &task.log_path);
        }
    });
    // ---------------------------------------------------------------- 选择目录
    //
    // "选择…" is a real picker now: it used to open the parent folder in
    // Explorer, which was both a surprising side effect and the path that
    // produced the `explorer.exe - Application Error` dialog.
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_browse_install_dir(move || {
        let Some(ui) = weak.upgrade() else { return };
        let (app_id, initial, picker_title, picker_failed) = {
            let Ok(state) = state.lock() else { return };
            let Some(selection) = state.selection.clone() else {
                ui.set_notice(state.i18n.t("notice.choose_server_first").into());
                return;
            };
            let initial = selection
                .install_dir
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| state.settings.servers_root(&state.paths));
            (
                selection.app_id,
                initial,
                state.i18n.t("dialog.pick_install_dir").to_string(),
                state.i18n.t("notice.picker_failed").to_string(),
            )
        };
        let state = state.clone();
        let handle = ui.as_weak();
        let dialog = std::thread::Builder::new()
            .name("pick-install-dir".into())
            .spawn(move || {
                let Some(picked) = shell::pick_folder(&picker_title, Some(&initial)) else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    let Ok(mut state) = state.lock() else { return };
                    if let Err(error) = state.set_install_override(app_id, picked.clone()) {
                        ui.set_notice(redact(&format!("{error:#}")).into());
                        return;
                    }
                    if state
                        .selection
                        .as_ref()
                        .is_some_and(|selection| selection.app_id == app_id)
                    {
                        if let Some(selection) = state.selection.as_mut() {
                            selection.install_dir = picked.clone();
                        }
                    }
                    update_selection(&ui, &mut state);
                    ui.set_notice(
                        state
                            .i18n
                            .format(
                                "notice.install_dir_saved",
                                &[("path", &picked.display().to_string())],
                            )
                            .into(),
                    );
                });
            });
        if let Err(error) = dialog {
            tracing::warn!(%error, "failed to start the folder picker");
            ui.set_notice(picker_failed.into());
        }
    });

    // Typing (or pasting) a directory is validated only on Enter: persisting on
    // every keystroke would reject half-typed paths and spam the notice line.
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_install_dir_accepted(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let Some(app_id) = state.selection.as_ref().map(|selection| selection.app_id) else {
            ui.set_notice(state.i18n.t("notice.choose_server_to_edit_dir").into());
            return;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            ui.set_notice(state.i18n.t("notice.install_dir_empty").into());
            return;
        }
        let directory = std::path::PathBuf::from(trimmed);
        if let Err(error) = state.set_install_override(app_id, directory.clone()) {
            ui.set_notice(redact(&format!("{error:#}")).into());
            return;
        }
        if let Some(selection) = state.selection.as_mut() {
            selection.install_dir = directory.clone();
        }
        update_selection(&ui, &mut state);
        ui.set_notice(
            state
                .i18n
                .format(
                    "notice.install_dir_saved",
                    &[("path", &directory.display().to_string())],
                )
                .into(),
        );
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    let hint_state = state_arc.clone();
    ui.on_pick_servers_root(move || {
        let Some(ui) = weak.upgrade() else { return };
        let initial = state
            .lock()
            .ok()
            .map(|state| state.settings.servers_root(&state.paths))
            .unwrap_or_default();
        let handle = ui.as_weak();
        let hint_state_for_pick = hint_state.clone();
        let picker_title = hint_state
            .lock()
            .map(|state| state.i18n.t("dialog.pick_servers_root").to_string())
            .unwrap_or_default();
        let dialog = std::thread::Builder::new()
            .name("pick-servers-root".into())
            .spawn(move || {
                let Some(picked) = shell::pick_folder(&picker_title, Some(&initial)) else {
                    return;
                };
                let hint = hint_state_for_pick
                    .lock()
                    .map(|state| state.i18n.t("settings.servers_root_selected").to_string())
                    .unwrap_or_default();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    ui.set_servers_root(picked.display().to_string().into());
                    ui.set_settings_hint(hint.into());
                    ui.invoke_settings_changed();
                });
            });
        if let Err(error) = dialog {
            tracing::warn!(%error, "failed to start the server-root picker");
            let hint = hint_state
                .lock()
                .map(|state| state.i18n.t("settings.picker_failed").to_string())
                .unwrap_or_default();
            ui.set_settings_hint(hint.into());
        }
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_browse_steamcmd(move || {
        let Some(ui) = weak.upgrade() else { return };
        let (executable, fallback, i18n) = {
            let Ok(state) = state.lock() else { return };
            let dir = state.settings.steamcmd_dir(&state.paths);
            let fallback = if dir.exists() {
                dir.clone()
            } else {
                state.paths.data_dir()
            };
            (
                state.settings.steamcmd_path.clone(),
                fallback,
                state.i18n.clone(),
            )
        };
        // "打开所在目录" should land on the file itself when it exists, which is
        // what the shell's reveal verb does; otherwise show the folder.
        let revealed = executable
            .as_deref()
            .filter(|path| path.is_file())
            .is_some_and(|path| shell::reveal_path(path).is_ok());
        if !revealed {
            open_path(&ui, &i18n, &fallback);
        }
    });

    // Settings page: pick an existing steamcmd.exe instead of typing its path.
    let state = state_arc.clone();
    let weak = ui.as_weak();
    let hint_state = state_arc.clone();
    ui.on_pick_steamcmd_file(move || {
        let Some(ui) = weak.upgrade() else { return };
        let initial = {
            let Ok(state) = state.lock() else { return };
            state
                .settings
                .steamcmd_dir(&state.paths)
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| state.paths.data_dir())
        };
        let handle = ui.as_weak();
        let picker_title = hint_state
            .lock()
            .map(|state| state.i18n.t("dialog.pick_steamcmd").to_string())
            .unwrap_or_default();
        let dialog = std::thread::Builder::new()
            .name("pick-steamcmd".into())
            .spawn(move || {
                let Some(picked) = shell::pick_file(&picker_title, Some(&initial)) else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    // Only pre-fills the field: the path is validated and written
                    // by the same immediate settings callback as a typed one.
                    ui.set_manual_steamcmd_path(picked.display().to_string().into());
                    ui.set_steamcmd_source(1);
                    ui.invoke_settings_changed();
                });
            });
        if let Err(error) = dialog {
            tracing::warn!(%error, "failed to start the file picker");
            let hint = hint_state
                .lock()
                .map(|state| state.i18n.t("settings.picker_failed").to_string())
                .unwrap_or_default();
            ui.set_settings_hint(hint.into());
        }
    });

    let tx = command_tx.clone();
    ui.on_install_steamcmd(move || {
        let _ = tx.send(Command::InstallSteamcmd);
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_open_install_dir(move || {
        let Some(ui) = weak.upgrade() else { return };
        let (target, i18n) = {
            let Ok(state) = state.lock() else { return };
            let target = if ui.get_page() == 2 {
                state.settings.servers_root(&state.paths)
            } else {
                let Some(selection) = &state.selection else {
                    ui.set_notice(state.i18n.t("notice.no_server_selected").into());
                    return;
                };
                selection.install_dir.clone()
            };
            (target, state.i18n.clone())
        };
        if !target.exists() {
            ui.set_notice(
                i18n.format(
                    "notice.not_installed_at",
                    &[("path", &target.display().to_string())],
                )
                .into(),
            );
            return;
        }
        open_path(&ui, &i18n, &target);
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_open_log_dir(move || {
        let Some(ui) = weak.upgrade() else { return };
        let (target, i18n) = {
            let Ok(state) = state.lock() else { return };
            (state.paths.logs_dir(), state.i18n.clone())
        };
        let _ = std::fs::create_dir_all(&target);
        open_logs(&ui, &i18n, &target);
    });
    let tx = command_tx.clone();
    ui.on_refresh_versions(move || {
        let _ = tx.send(Command::RefreshVersions { force: true });
    });
    let tx = command_tx.clone();
    ui.on_clear_catalog_cache(move || {
        let _ = tx.send(Command::ClearCatalogCache);
    });
    let weak = ui.as_weak();
    ui.on_open_add_source(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_add_source_url("".into());
        ui.set_add_source_name("".into());
        ui.set_add_source_open(true);
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tx = command_tx.clone();
    ui.on_confirm_add_source(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let url = ui.get_add_source_url().to_string();
        let name = ui.get_add_source_name().to_string();
        let url = url.trim().to_string();
        if !crate::catalog::is_https_url(&url) {
            ui.set_notice(state.i18n.t("catalog.source.notice.invalid_url").into());
            return;
        }
        ui.set_add_source_open(false);
        if state.settings.catalog_sources_notice_acknowledged {
            let _ = tx.send(Command::AddCatalogSource { url, name });
        } else {
            state.pending_source_add = Some((url, name));
            ui.set_source_notice_open(true);
        }
    });
    let weak = ui.as_weak();
    ui.on_cancel_add_source(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_add_source_open(false);
        }
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tx = command_tx.clone();
    ui.on_confirm_source_notice(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        ui.set_source_notice_open(false);
        if let Some((url, name)) = state.pending_source_add.take() {
            let mut settings = state.settings.clone();
            settings.catalog_sources_notice_acknowledged = true;
            if let Err(error) = state.commit_settings(settings) {
                tracing::warn!(%error, "failed to persist the catalog source notice acknowledgement");
            }
            let _ = tx.send(Command::AddCatalogSource { url, name });
        }
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_cancel_source_notice(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_source_notice_open(false);
        if let Ok(mut state) = state.lock() {
            state.pending_source_add = None;
        }
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    ui.on_refresh_catalog_source(move |index| {
        let Ok(state) = state.lock() else { return };
        if let Some(source) = state.catalog.sources().get(index as usize) {
            let _ = tx.send(Command::RefreshCatalogSource {
                id: source.id.clone(),
            });
        }
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    ui.on_toggle_catalog_source(move |index| {
        let Ok(state) = state.lock() else { return };
        if let Some(source) = state.catalog.sources().get(index as usize) {
            let _ = tx.send(Command::SetCatalogSourceEnabled {
                id: source.id.clone(),
                enabled: !source.enabled,
            });
        }
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    ui.on_remove_catalog_source(move |index| {
        let Ok(state) = state.lock() else { return };
        if let Some(source) = state.catalog.sources().get(index as usize) {
            let _ = tx.send(Command::RemoveCatalogSource {
                id: source.id.clone(),
            });
        }
    });
    let tx = command_tx.clone();
    ui.on_refresh_all_catalog_sources(move || {
        let _ = tx.send(Command::RefreshAllCatalogSources);
    });
    let tx = command_tx.clone();
    let weak = ui.as_weak();
    ui.on_test_proxy(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_proxy_testing(true);
        }
        let _ = tx.send(Command::TestProxy);
    });
    let tx = command_tx.clone();
    ui.on_export_diagnostics(move || {
        let _ = tx.send(Command::ExportDiagnostics);
    });
    let tx = command_tx.clone();
    ui.on_check_updates(move || {
        let _ = tx.send(Command::CheckUpdates { download: false });
    });
    let tx = command_tx.clone();
    ui.on_download_update(move || {
        let _ = tx.send(Command::CheckUpdates { download: true });
    });
    let tx = command_tx.clone();
    ui.on_pause_update(move || {
        let _ = tx.send(Command::PauseUpdateDownload);
    });
    let tx = command_tx.clone();
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_install_update(move || {
        let Some(ui) = weak.upgrade() else { return };
        if !ui.get_update_ready() {
            return;
        }
        let active = state
            .lock()
            .map(|state| state.queue.active_task().is_some())
            .unwrap_or(false);
        if active {
            ui.set_update_confirm_open(true);
            return;
        }
        let result = match state.lock() {
            Ok(state) => spawn_staged_update(&state),
            Err(_) => Err("application state was poisoned".into()),
        };
        match result {
            Ok(()) => request_quit(&state, &tx),
            Err(error) => {
                ui.set_notice(redact(&format!("update helper failed: {error}")).into());
            }
        }
    });
    let tx = command_tx.clone();
    let weak_ui = ui.as_weak();
    let tx_wait = tx.clone();
    ui.on_update_wait(move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.set_update_confirm_open(false);
        }
        let _ = tx_wait.send(Command::PrepareUpdate { stop: false });
    });
    let weak_ui = ui.as_weak();
    let tx_stop = tx.clone();
    ui.on_update_stop(move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.set_update_confirm_open(false);
        }
        let _ = tx_stop.send(Command::PrepareUpdate { stop: true });
    });
    let weak_ui = ui.as_weak();
    ui.on_update_cancel(move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.set_update_confirm_open(false);
        }
    });
    let weak_ui = ui.as_weak();
    let tx_steam_continue = command_tx.clone();
    ui.on_steam_conflict_continue(move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.set_steam_conflict_open(false);
        }
        let _ = tx_steam_continue.send(Command::ConfirmSteamConflict);
    });
    let weak_ui = ui.as_weak();
    let tx_steam_cancel = command_tx.clone();
    ui.on_steam_conflict_cancel(move || {
        if let Some(ui) = weak_ui.upgrade() {
            ui.set_steam_conflict_open(false);
        }
        let _ = tx_steam_cancel.send(Command::CancelSteamConflict);
    });

    let _state = state_arc.clone();
    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tray_for_settings = tray_handle.clone();
    // Settings apply on change: there is no 保存设置 button any more, so every
    // control commits itself and a failed validation only reports in the hint line.
    ui.on_settings_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        if state.settings_read_only {
            sync_settings_controls(&ui, &state);
            let message = state.i18n.t("settings.read_only").to_string();
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.into());
            return;
        }
        let candidate = match apply_settings_values(&ui, &state.settings, &state.i18n) {
            Ok(candidate) => candidate,
            Err(error) => {
                ui.set_settings_hint(redact(&format!("{error:#}")).into());
                ui.set_notice(redact(&format!("{error:#}")).into());
                return;
            }
        };
        if let Err(error) = state.commit_settings(candidate) {
            sync_settings_controls(&ui, &state);
            let notice = format!(
                "{}: {}",
                state.i18n.t("settings.save_failed"),
                redact(&format!("{error:#}"))
            );
            ui.set_settings_hint(notice.clone().into());
            ui.set_notice(notice.into());
            return;
        }
        set_dark(&ui, &state.settings);
        let username = ui.get_username().to_string();
        let save_username = ui.get_save_username();
        let save_password = ui.get_save_password();
        let mode = if save_password && save_username {
            CredentialSaveMode::UsernameAndPassword
        } else if save_username {
            CredentialSaveMode::UsernameOnly
        } else {
            CredentialSaveMode::None
        };
        // The settings file is the authoritative record and must be written even
        // when the credential store refuses (for example "remember username" with
        // an empty field). Chaining the two writes made a credential problem look
        // like a settings problem and silently dropped the change.
        let credential_result = if mode == CredentialSaveMode::None {
            state
                .credential_store
                .delete()
                .map(|()| Credentials::new("", ""))
        } else {
            let existing = state.credential_store.load().ok().flatten();
            let mut credentials = existing.clone().unwrap_or_else(|| Credentials::new("", ""));
            // "Save password" must never invent or erase a password: an empty
            // password field means "keep what is stored for this account".
            if credentials.username != username {
                credentials.password.clear();
            }
            credentials.username = username;
            if mode == CredentialSaveMode::UsernameAndPassword && credentials.password.is_empty() {
                if let Some(saved) = existing.filter(|item| item.username == credentials.username) {
                    if !saved.password.is_empty() {
                        credentials.password = saved.password;
                    }
                }
            }
            if mode == CredentialSaveMode::UsernameOnly {
                credentials.password.clear();
            }
            state
                .credential_store
                .save(mode, &credentials)
                .map(|()| credentials.clone())
        };
        let saved_text = state.i18n.t("settings.saved").to_string();
        let notice = match credential_result {
            Ok(_) => saved_text.clone(),
            Err(error) => format!(
                "{} {}",
                saved_text,
                state.i18n.format(
                    "notice.credentials_not_saved",
                    &[("detail", &format!("{error:#}"))]
                )
            ),
        };
        {
            let language = state.settings.language.clone();
            let locales = state.paths.locales_dir();
            state.i18n.set_language(&language);
            let _ = state.i18n.load_external_dir(&locales);
            ui.set_labels(localized_text(&state.i18n));
            if let Some(tray) = &tray_for_settings {
                tray.update_labels(tray_labels(&state.i18n));
            }
            // Status lines are plain strings, so they keep whatever language was
            // active when they were written. Regenerate the ones the settings
            // page owns; task/update progress text is re-emitted by the backend.
            let saved_text = state.i18n.t("settings.saved").to_string();
            ui.set_settings_hint(saved_text.into());
            if state.staged_update.is_none() {
                ui.set_updater_state(state.i18n.t("status.not_checked").into());
            }
            let english = state.i18n.language() == Language::EnUs;
            if let Some(app_id) = state.selection.as_ref().map(|selection| selection.app_id) {
                let entry = state
                    .catalog
                    .all_entries()
                    .find(|entry| entry.app_id == app_id)
                    .cloned();
                if let (Some(selection), Some(entry)) = (state.selection.as_mut(), entry) {
                    selection.name = if english {
                        entry.name
                    } else {
                        entry.label().to_string()
                    };
                }
            }
            update_selection(&ui, &mut state);
            state.touch();
        }
        ui.set_settings_hint(notice.clone().into());
        ui.set_notice(notice.into());
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_save_custom(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let Some(selection) = state.selection.clone() else {
            return;
        };
        let mut entry = CatalogEntry::manual(selection.app_id, selection.name);
        entry.custom = true;
        let catalog_path = state.paths.catalog_file();
        let result = state.catalog.save_custom_transaction(entry, &catalog_path);
        match result {
            Ok(()) => {
                state.touch();
                ui.set_notice(state.i18n.t("notice.custom_saved").into());
            }
            Err(error) => ui.set_notice(redact(&format!("{error:#}")).into()),
        }
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_remove_custom(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        let query = ui.get_search_text().to_string();
        let entries: Vec<CatalogEntry> = visible_entries(
            &state,
            &query,
            ui.get_catalog_filter(),
            ui.get_catalog_genre().as_str(),
        )
        .into_iter()
        .cloned()
        .collect();
        let Some(entry) = entries.get(index as usize) else {
            return;
        };
        let app_id = entry.app_id;
        match state.delete_custom_entry(app_id) {
            Ok(()) => {
                update_selection(&ui, &mut state);
                ui.set_notice(
                    state
                        .i18n
                        .format("notice.custom_deleted", &[("id", &app_id.to_string())])
                        .into(),
                );
            }
            Err(error) => ui.set_notice(redact(&format!("{error:#}")).into()),
        }
    });

    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_choose_theme(move |mode| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        if state.settings_read_only {
            sync_settings_controls(&ui, &state);
            let message = state.i18n.t("settings.read_only").to_string();
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.into());
            return;
        }
        let mut candidate = state.settings.clone();
        candidate.theme = match mode {
            1 => Theme::Dark,
            2 => Theme::Light,
            _ => Theme::System,
        };
        if let Err(error) = state.commit_settings(candidate) {
            sync_settings_controls(&ui, &state);
            let message = format!(
                "{}: {}",
                state.i18n.t("settings.save_failed"),
                redact(&format!("{error:#}"))
            );
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.into());
        } else {
            set_dark(&ui, &state.settings);
        }
    });

    let weak = ui.as_weak();
    ui.on_setup_back(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_setup_hint("".into());
            ui.set_setup_step((ui.get_setup_step() - 1).max(0));
        }
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_setup_finish(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        if state.settings_read_only {
            sync_settings_controls(&ui, &state);
            ui.set_setup_open(false);
            let message = state.i18n.t("settings.read_only").to_string();
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.into());
            return;
        }
        let mut candidate = match apply_settings_values(&ui, &state.settings, &state.i18n) {
            Ok(candidate) => candidate,
            Err(error) => {
                ui.set_setup_hint(redact(&format!("{error:#}")).into());
                return;
            }
        };
        // The first-run overlay is part of the main window's UI tree. It is
        // hidden rather than removed, so finish must close only that overlay.
        // Persist the choice as a best-effort marker; an unwritable settings
        // file must not trap the operator in the guide.
        candidate.setup_complete = true;
        let save_error = state.commit_settings(candidate).err();
        if save_error.is_some() {
            sync_settings_controls(&ui, &state);
        } else {
            set_dark(&ui, &state.settings);
        }
        ui.set_setup_open(false);
        ui.set_setup_hint("".into());
        let message = match save_error {
            Some(error) => state
                .i18n
                .format("settings.save_failed", &[("detail", &error.to_string())]),
            None => state.i18n.t("settings.saved").to_string(),
        };
        ui.set_settings_hint(message.clone().into());
        ui.set_notice(message.into());
        state.touch();
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_setup_next(move || {
        let Some(ui) = weak.upgrade() else { return };
        let step = ui.get_setup_step();
        let Ok(mut state) = state.lock() else { return };
        if let Err(error) = apply_settings_from_ui(&ui, &mut state) {
            ui.set_setup_hint(redact(&format!("{error:#}")).into());
            return;
        }
        if step == 1 {
            let source_ok = state.settings.steamcmd_source != SteamCmdSource::Manual
                || state
                    .settings
                    .steamcmd_path
                    .as_ref()
                    .is_some_and(|path| path.is_file());
            if !source_ok {
                ui.set_setup_hint(state.i18n.t("settings.manual_source_invalid").into());
                return;
            }
            ui.set_setup_source_valid(true);
        }
        if step == 2 {
            let directory_ok = state
                .settings
                .servers_root
                .as_ref()
                .is_none_or(|path| path.is_absolute());
            if !directory_ok {
                ui.set_setup_hint(state.i18n.t("settings.root_must_be_absolute").into());
                return;
            }
            ui.set_setup_directory_valid(true);
        }
        ui.set_setup_hint("".into());
        ui.set_setup_step((step + 1).min(3));
        state.touch();
    });

    let tray_available = tray_handle.is_some();
    let weak = ui.as_weak();
    let state = state_arc.clone();
    ui.on_close_to_tray(move || {
        let Some(ui) = weak.upgrade() else { return };
        let notice_key = if tray_available {
            match ui.window().hide() {
                Ok(()) => "notice.window_hidden",
                Err(error) => {
                    tracing::warn!(%error, "failed to hide the window; minimizing instead");
                    ui.window().set_minimized(true);
                    "notice.window_minimized"
                }
            }
        } else {
            ui.window().set_minimized(true);
            "notice.window_minimized"
        };
        if let Ok(state) = state.lock() {
            ui.set_notice(state.i18n.t(notice_key).into());
        }
    });
    // The OS close button asks the operator to choose between quitting and
    // hiding the window. KeepWindowShown prevents Slint from destroying the
    // window before that choice is made.
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_exit_confirm_open(true);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    let state = state_arc.clone();
    let tx = command_tx.clone();
    ui.on_quit_app(move || {
        // Ask the running task to stop, but leave queue persistence to the exit
        // barrier after `ui.run()` returns: writing an Active queue here would
        // record a task no process is working on.
        request_quit(&state, &tx);
    });

    let state = state_arc.clone();
    let command_tx_for_exit = command_tx.clone();
    let command_failure_message = state
        .lock()
        .map(|state| state.i18n.t("error.command_worker_failed").to_string())
        .unwrap_or_else(|_| "Command worker panicked; restart the application.".into());
    let worker = std::thread::spawn(move || {
        while let Ok(command) = command_rx.recv() {
            if matches!(command, Command::Quit) {
                break;
            }
            // A panic in one command must not silently kill the worker: every
            // later command would be dropped with no visible failure.
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match state.lock() {
                    Ok(mut state) => state.start(command, &event_tx),
                    Err(_) => Err(anyhow::anyhow!("application state was poisoned")),
                }));
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let _ = event_tx.send(BackendEvent::Notice {
                        message: redact(&format!("{error:#}")),
                        error: true,
                    });
                }
                Err(_) => {
                    let _ = event_tx.send(BackendEvent::Notice {
                        message: command_failure_message.clone(),
                        error: true,
                    });
                }
            }
        }
    });

    {
        let mut state = state_arc.lock().expect("app state poisoned");
        if let Some(entry) = state.catalog.featured().first() {
            state.selection = Some(state.selection_for(entry));
        }
        if let Some(app_id) = state.settings.last_selected_app_id {
            let saved_entry = state
                .catalog
                .all_entries()
                .find(|entry| entry.app_id == app_id)
                .cloned();
            if let Some(entry) = saved_entry {
                state.selection = Some(state.selection_for(&entry));
            }
        }
        if let Ok(manager) = state.manager() {
            ui.set_steamcmd_path(manager.executable().display().to_string().into());
        }
        update_selection(&ui, &mut state);
        let mut startup_feedback = startup_update_feedback.take();
        if let Some(warning) = state.settings_warning.take() {
            let message = if state.settings_read_only {
                state.i18n.t("settings.read_only").to_string()
            } else if let Some(path) = &state.settings_recovery_path {
                state.i18n.format(
                    "settings.recovered_warning",
                    &[("path", &path.display().to_string())],
                )
            } else {
                warning
            };
            ui.set_settings_hint(message.clone().into());
            ui.set_notice(message.clone().into());
            if let Some((_, existing)) = &mut startup_feedback {
                existing.push_str("\n\n");
                existing.push_str(&message);
            } else {
                startup_feedback =
                    Some((state.i18n.t("settings.warning_title").to_string(), message));
            }
        }
        if let Some(warning) = state.catalog.warning() {
            ui.set_notice(warning.into());
        }
        if let Some(backup) = state.queue_quarantine.take() {
            ui.set_notice(
                state
                    .i18n
                    .format(
                        "notice.queue_quarantined",
                        &[("path", &backup.display().to_string())],
                    )
                    .into(),
            );
        }
        let interrupted = state.queue.interrupted_ids().len();
        if interrupted > 0 {
            ui.set_notice(
                state
                    .i18n
                    .format(
                        "notice.interrupted_tasks",
                        &[("count", &interrupted.to_string())],
                    )
                    .into(),
            );
        }
        if state.queue.queue_paused() {
            ui.set_notice(state.i18n.t("notice.queue_paused").into());
        }
        if !state.pending_recoveries.is_empty() {
            ui.set_page(1);
            ui.set_notice(
                state
                    .i18n
                    .format(
                        "notice.pending_recoveries",
                        &[("count", &state.pending_recoveries.len().to_string())],
                    )
                    .into(),
            );
        }
        if let Some((title, message)) = startup_feedback {
            ui.set_feedback_title(title.into());
            ui.set_feedback_message(message.clone().into());
            ui.set_feedback_open(true);
            ui.set_notice(message.into());
        }
        // Auto-update is an explicit setting, so it must actually run at startup.
        // It is throttled to once per day and only checks the version; installing
        // still requires the verified download path.
        if state.settings.auto_update {
            let last = state.settings.last_catalog_refresh.unwrap_or(0);
            let now = now_seconds();
            if now.saturating_sub(last) >= 24 * 60 * 60 {
                let _ = command_tx.send(Command::CheckUpdates { download: false });
                state.settings.last_catalog_refresh = Some(now);
                let _ = state.persist_settings();
            }
        }
        // Version information is a cache, so the startup sweep only asks for
        // entries that are missing a build id or are older than the cache window.
        let _ = command_tx.send(Command::RefreshVersions { force: false });
        // Enabled catalog sources are checked once per launch unless the
        // operator turned the startup check off.
        if state.settings.catalog_sources_auto_check
            && state.catalog.sources().iter().any(|source| source.enabled)
        {
            let _ = command_tx.send(Command::RefreshAllCatalogSources);
        }
        let mut rendered_revision = u64::MAX;
        refresh(&ui, &state, &[], &mut rendered_revision);
    }
    ui.run()?;

    // Exit barrier: ask the running task to stop, let the command worker drain,
    // and only then persist. Persisting an Active queue would otherwise leave a
    // task that no process is working on.
    if let Ok(state) = state_arc.lock() {
        state.stop.store(true, Ordering::Release);
    }
    let _ = command_tx_for_exit.send(Command::Quit);
    let _ = worker.join();
    // Give the task worker a bounded window to observe the stop flag and publish
    // its terminal event before the queue is written.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let still_active = state_arc
            .lock()
            .map(|state| state.queue.active_task().is_some())
            .unwrap_or(false);
        if !still_active || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Ok(mut state) = state_arc.lock() {
        if let Some(task) = state.queue.active_task().map(|task| task.id.clone()) {
            // A worker that did not finish within the budget is recorded as
            // interrupted instead of silently claiming to still be running.
            let _ = state
                .queue
                .transition(&task, TaskStatus::Interrupted, now_seconds());
        }
        let size = ui.window().size();
        let scale = ui.window().scale_factor();
        let logical = size.to_logical(scale);
        state.settings.window_width = logical.width.round().max(980.0) as u32;
        state.settings.window_height = logical.height.round().max(640.0) as u32;
        state.settings.window_maximized = ui.window().is_maximized();
        let _ = state.queue.persist();
        let _ = state.persist_settings();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn catalog_filters_keep_featured_and_favorites() {
        let catalog = Catalog::default();
        let all = catalog.all_entries().collect::<Vec<_>>();
        let favorite_id = all.first().unwrap().app_id;
        let mut favorites = BTreeSet::new();
        favorites.insert(favorite_id);

        let featured = filter_catalog_entries(all.clone(), 1, &favorites, "");
        assert!(!featured.is_empty());
        assert!(featured.iter().all(|entry| !entry.custom));

        let selected = filter_catalog_entries(all.clone(), 2, &favorites, "");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].app_id, favorite_id);

        assert_eq!(
            filter_catalog_entries(all.clone(), 0, &favorites, "").len(),
            all.len()
        );
    }

    #[test]
    fn genre_filter_narrows_and_never_offers_the_generic_marker() {
        let catalog = Catalog::default();
        let all = catalog.all_entries().collect::<Vec<_>>();
        let favorites = BTreeSet::new();

        // `dedicated-server` is on every entry, so it must not appear as a filter
        // and must never narrow the list.
        let genres = catalog.genres();
        assert!(!genres.iter().any(|genre| genre == "dedicated-server"));
        assert!(!genres.is_empty());
        assert_eq!(
            filter_catalog_entries(all.clone(), 0, &favorites, "dedicated-server").len(),
            0
        );

        for genre in &genres {
            let narrowed = filter_catalog_entries(all.clone(), 0, &favorites, genre);
            assert!(!narrowed.is_empty(), "{genre} matched nothing");
            assert!(
                narrowed
                    .iter()
                    .all(|entry| entry.genres().any(|value| value == genre)),
                "{genre} matched an entry without that genre"
            );
            assert!(
                narrowed.len() < all.len(),
                "{genre} did not narrow the list"
            );
        }
    }

    #[test]
    fn a_custom_entry_has_no_genre_and_a_genre_filter_hides_it() {
        let entry = CatalogEntry::manual(999_999, "Custom");
        let favorites = BTreeSet::new();
        let entries = vec![&entry];
        assert_eq!(
            filter_catalog_entries(entries.clone(), 0, &favorites, "").len(),
            1
        );
        assert!(filter_catalog_entries(entries, 0, &favorites, "射击").is_empty());
    }

    #[test]
    fn remote_entries_appear_under_featured_and_carry_a_source_badge() {
        let dir = std::env::temp_dir().join(format!(
            "steamserver-app-source-{}-{}",
            std::process::id(),
            now_seconds()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.json");
        let mut catalog = Catalog::default();
        let source = catalog
            .add_source("https://example.com/servers.json", "社区仓库", true, &path)
            .unwrap();
        catalog
            .apply_source_entries(
                &source.id,
                vec![CatalogEntry {
                    app_id: 999_001,
                    name: "Community Server".into(),
                    source: source.id.clone(),
                    categories: vec!["dedicated-server".into(), "射击".into()],
                    ..CatalogEntry::default()
                }],
                None,
                None,
                1,
                &path,
            )
            .unwrap();
        let favorites = BTreeSet::new();
        let all = catalog.all_entries().collect::<Vec<_>>();
        // The "精选" tab means "not custom": remote entries belong there.
        let featured = filter_catalog_entries(all.clone(), 1, &favorites, "");
        assert!(featured.iter().any(|entry| entry.app_id == 999_001));

        let i18n = I18n::new("zh-CN");
        let entry = catalog.find(999_001).unwrap();
        let model = game_model(&[entry], &catalog, &i18n, &Settings::default());
        let row = model.row_data(0).unwrap();
        assert_eq!(row.badge.as_str(), "社区仓库");
        assert!(row.featured);
        // Built-in entries carry no badge.
        let builtin = catalog.find(740).unwrap();
        let model = game_model(&[builtin], &catalog, &i18n, &Settings::default());
        assert_eq!(model.row_data(0).unwrap().badge.as_str(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_log_buffer_stays_bounded_and_redacted() {
        let mut lines = Vec::new();
        for index in 0..10_000 {
            push_ui_log(&mut lines, &format!("line {index} password=secret"));
        }
        assert_eq!(lines.len(), UI_LOG_LINES);
        assert!(lines.iter().all(|line| !line.contains("secret")));
    }

    #[test]
    fn update_preparation_pauses_queue_and_can_stop_active_work() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-update-preparation-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths).expect("initialize app state");
        let (events, receiver) = mpsc::channel();

        state
            .start(Command::PrepareUpdate { stop: false }, &events)
            .expect("prepare update");
        assert!(state.queue.queue_paused());
        assert!(state.pending_update_after_tasks);
        assert!(!state.stop.load(Ordering::Acquire));
        assert!(matches!(
            receiver.try_recv(),
            Ok(BackendEvent::UpdateInstallReady)
        ));

        state
            .start(Command::PrepareUpdate { stop: true }, &events)
            .expect("prepare update and stop work");
        assert!(state.stop.load(Ordering::Acquire));

        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    fn start_command(app_id: u32, install_dir: PathBuf) -> Command {
        Command::Start {
            id: format!("{app_id}-{}", uuid::Uuid::new_v4()),
            app_id,
            name: format!("App {app_id}"),
            install_dir,
            kind: TaskKind::Install,
            options: Box::new(TaskOptions {
                login_mode: "anonymous".into(),
                anonymous: true,
                ..TaskOptions::default()
            }),
            password: String::new(),
            beta_password: String::new(),
            guard_code: String::new(),
        }
    }

    #[test]
    fn queued_task_becomes_failed_when_manager_configuration_is_invalid() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-queued-failure-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths).expect("initialize app state");
        state.settings.steamcmd_source = SteamCmdSource::Manual;
        state.settings.steamcmd_path = None;
        let (events, _receiver) = mpsc::channel();
        let install_dir = root.join("servers").join("740");
        state
            .start(start_command(740, install_dir), &events)
            .expect("start should turn the configuration error into a task failure");
        let task = state.queue.tasks().first().expect("queued task recorded");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(task
            .error
            .as_deref()
            .is_some_and(|error| error.contains("steamcmd.exe")));
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unfinished_recovery_gate_blocks_new_and_retried_tasks() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-recovery-gate-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths).expect("initialize app state");
        let entry = state.catalog.featured().first().cloned().unwrap();
        let selection = state.selection_for(&entry);
        state.selection = Some(selection.clone());
        state.pending_recoveries.push(RecoveryState {
            session_id: uuid::Uuid::new_v4().to_string(),
            app_id: selection.app_id,
            target_dir: selection.install_dir.clone(),
            staged_dir: selection
                .install_dir
                .parent()
                .unwrap()
                .join(".staging")
                .join("staged"),
            previous_dir: None,
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: 1,
        });
        assert!(!state.can_start());
        let (events, _receiver) = mpsc::channel();
        assert!(state
            .start(
                start_command(selection.app_id, selection.install_dir),
                &events,
            )
            .is_err());
        assert!(state.queue.tasks().is_empty());
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn runtime_task_failure_reloads_its_recovery_journal_before_next_start() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-runtime-recovery-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths.clone()).expect("initialize app state");
        let target = paths.servers_dir().join("runtime");
        let staged = paths.staging_dir().join("staged-runtime");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let recovery = RecoveryState {
            session_id: session_id.clone(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged,
            previous_dir: None,
            phase: InstallPhase::Downloading,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: 1,
        };
        crate::installer::write_recovery_marker(&paths.staging_dir().join(".recovery"), &recovery)
            .unwrap();
        let id = "740-runtime";
        let mut task = Task::new(
            id,
            740,
            "Runtime test",
            TaskKind::Install,
            target.clone(),
            1,
        );
        task.staging_dir = paths.staging_dir().join("740-runtime");
        state.queue.enqueue(task).unwrap();
        let now = now_seconds();
        state.queue.start_next(now).unwrap();
        state
            .queue
            .transition(id, TaskStatus::Downloading, now)
            .unwrap();
        let (events, _receiver) = mpsc::channel();
        state.finish(id, TaskStatus::Failed, None, &events).unwrap();
        assert!(state
            .pending_recoveries
            .iter()
            .any(|state| state.session_id == session_id));
        let entry = state.catalog.featured().first().cloned().unwrap();
        let mut selection = state.selection_for(&entry);
        selection.install_dir = target;
        state.selection = Some(selection);
        assert!(!state.can_start());
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn recovery_state_clears_even_when_temporary_script_cleanup_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!(
            "steamserver-recovery-lock-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths.clone()).expect("initialize app state");
        let target = paths.servers_dir().join("recover-lock");
        let staged = paths.staging_dir().join("staged-recovery-lock");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("download.part"), b"partial").unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let recovery = RecoveryState {
            session_id: session_id.clone(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged.clone(),
            previous_dir: None,
            phase: InstallPhase::Downloading,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: 1,
        };
        crate::installer::write_recovery_marker(&paths.staging_dir().join(".recovery"), &recovery)
            .unwrap();
        let id = "740-recovery-lock";
        let mut task = Task::new(id, 740, "Recovery lock", TaskKind::Install, target, 1);
        task.staging_dir = staged;
        task.log_path = paths.logs_dir().join(format!("{id}.log"));
        std::fs::create_dir_all(paths.logs_dir()).unwrap();
        let script_dir = paths.logs_dir().join(format!("script-{id}"));
        std::fs::create_dir_all(&script_dir).unwrap();
        let locked_file = script_dir.join("job.cfg");
        std::fs::write(&locked_file, b"locked").unwrap();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_file)
            .unwrap();
        state.queue.enqueue(task).unwrap();
        let now = now_seconds();
        state.queue.start_next(now).unwrap();
        state
            .queue
            .transition(id, TaskStatus::Downloading, now)
            .unwrap();
        state
            .queue
            .transition(id, TaskStatus::Interrupted, now)
            .unwrap();
        state.pending_recoveries.push(recovery);
        let (events, _receiver) = mpsc::channel();
        state
            .start(
                Command::Recover {
                    id: id.into(),
                    action: RecoveryAction::DiscardStaging,
                },
                &events,
            )
            .unwrap();
        assert!(state.pending_recoveries.is_empty());
        assert_eq!(state.queue.tasks()[0].status, TaskStatus::Stopped);
        assert!(script_dir.exists());
        drop(_lock);
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_commit_failure_leaves_in_memory_settings_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-settings-rollback-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        let mut state = AppState::initialize(paths.clone()).expect("initialize app state");
        let before = state.settings.clone();
        let mut candidate = before.clone();
        candidate.servers_root = Some(root.join("new-servers"));
        let _ = std::fs::remove_file(paths.settings_file());
        std::fs::create_dir_all(paths.settings_file()).unwrap();
        assert!(state.commit_settings(candidate).is_err());
        assert_eq!(state.settings, before);
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn future_settings_schema_is_preserved_and_saving_is_disabled() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-settings-readonly-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        std::fs::create_dir_all(paths.data_dir()).unwrap();
        let original = br#"{"schemaVersion":99,"futureField":true}"#;
        std::fs::write(paths.settings_file(), original).unwrap();
        let mut state = AppState::initialize(paths.clone()).expect("initialize app state");
        assert!(state.settings_read_only);
        assert!(state.settings.setup_complete);
        let mut candidate = state.settings.clone();
        candidate.proxy_url = Some("http://127.0.0.1:7890".into());
        assert!(state.commit_settings(candidate).is_err());
        assert_eq!(std::fs::read(paths.settings_file()).unwrap(), original);
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_settings_warning_keeps_recovery_path_in_app_state() {
        let root = std::env::temp_dir().join(format!(
            "steamserver-settings-warning-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = DataPaths::from_root(&root);
        std::fs::create_dir_all(paths.data_dir()).unwrap();
        std::fs::write(paths.settings_file(), b"not json").unwrap();
        let state = AppState::initialize(paths).expect("initialize app state");
        assert!(state.settings_warning.is_some());
        assert!(state
            .settings_recovery_path
            .as_ref()
            .is_some_and(|path| path.is_file()));
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn terminal_update_sessions_produce_localized_feedback() {
        let i18n = I18n::new("en-US");
        let base = crate::updater::UpdateSession {
            schema_version: 1,
            session_id: "session".into(),
            phase: crate::updater::UpdatePhase::Failed,
            from_version: "v0.1.5".into(),
            to_version: "v0.2.0".into(),
            old_exe: PathBuf::from(r"C:\app\old.exe"),
            new_exe: PathBuf::from(r"C:\app\new.exe"),
            backup_exe: PathBuf::from(r"C:\app\backup.exe"),
            ready_marker: PathBuf::from(r"C:\app\ready"),
            expected_sha256: "a".repeat(64),
            old_exe_sha256: None,
            backup_sha256: None,
            started_at: "start".into(),
            updated_at: "end".into(),
            failure_reason: Some("health check failed".into()),
            result_reported: false,
        };
        let (title, message) = update_session_feedback(&i18n, &base).unwrap();
        assert!(title.contains("failed"));
        assert!(message.contains("health check failed"));

        let mut rolled_back = base.clone();
        rolled_back.phase = crate::updater::UpdatePhase::RolledBack;
        let (_, message) = update_session_feedback(&i18n, &rolled_back).unwrap();
        assert!(message.contains("v0.1.5"));
        assert!(message.contains("health check failed"));

        let mut completed = base;
        completed.phase = crate::updater::UpdatePhase::Completed;
        let (_, message) = update_session_feedback(&i18n, &completed).unwrap();
        assert!(message.contains("v0.2.0"));
    }

    #[test]
    fn production_app_source_has_no_hardcoded_chinese_ui_strings() {
        let source = include_str!("app.rs");
        let production = source
            .split("\n#[cfg(test)]")
            .next()
            .expect("production app source");
        let code = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let pattern = regex::Regex::new(r#""[^"\r\n]*\p{Han}[^"\r\n]*""#).unwrap();
        let matches = pattern
            .find_iter(&code)
            .map(|matched| matched.as_str())
            .collect::<Vec<_>>();
        assert!(matches.is_empty(), "hardcoded Chinese strings: {matches:?}");
    }

    #[test]
    fn managed_mode_ignores_a_stale_manual_steamcmd_path() {
        let i18n = I18n::new("en-US");
        let settings = Settings {
            steamcmd_source: SteamCmdSource::Managed,
            steamcmd_path: Some(PathBuf::from(r"Z:\removed\steamcmd.exe")),
            ..Settings::default()
        };
        assert!(validate_manual_steamcmd(&settings, &i18n).is_ok());
        let manual = Settings {
            steamcmd_source: SteamCmdSource::Manual,
            ..settings
        };
        assert!(validate_manual_steamcmd(&manual, &i18n).is_err());
    }

    #[test]
    fn account_tasks_are_not_offered_for_retry_without_one_time_credentials() {
        let mut task = Task::new(
            "account-retry",
            740,
            "Account task",
            TaskKind::Install,
            PathBuf::from(r"D:\servers\account-retry"),
            1,
        );
        task.status = TaskStatus::Failed;
        assert!(task_is_retryable(&task, None));
        task.options.anonymous = false;
        assert!(!task_is_retryable(&task, None));
    }
}
