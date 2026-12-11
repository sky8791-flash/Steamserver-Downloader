//! Application assembly and the Slint/backend event bridge.
//!
//! UI callbacks submit commands and immediately update only their own weak
//! window. A command worker owns the queue; Tokio workers perform blocking-free
//! SteamCMD/installer work and report structured events back to the UI thread.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::runtime::Runtime;

use crate::catalog::{Catalog, CatalogEntry, LoginHint};
use crate::config::{
    load_settings, save_settings, validate_proxy_url, DataPaths, Settings, SteamCmdSource, Theme,
    UpdateChannel,
};
use crate::credentials::{CredentialSaveMode, CredentialStore, Credentials};
use crate::diagnostics::{self, DiagnosticsOptions};
use crate::i18n::{I18n, Language};
use crate::installer::{InstallPhase, InstallRequest, RecoveryAction, RecoveryState};
use crate::logging::{cleanup_old_logs, redact, TaskLogWriter, TASK_LOG_RETENTION};
use crate::process::ProcessEvent;
use crate::shell;
use crate::steamapi::AppInfo;
use crate::steamcmd::{EventForwarder, SteamcmdManager};
use crate::tasks::{now_seconds, Task, TaskKind, TaskOptions, TaskProgress, TaskQueue, TaskStatus};
use crate::tray::{TrayEvent, TrayLabels, TrayRuntime};
use crate::updater::{GitHubClient, REPOSITORY};
use crate::{APP_NAME, VERSION};

slint::include_modules!();

const UI_LOG_LINES: usize = 500;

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
    TestProxy,
    ExportDiagnostics,
    /// `download` also fetches and verifies the release asset, preparing the
    /// update session the helper needs; a bare check only reports the version.
    CheckUpdates {
        download: bool,
    },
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
    Updates(String),
    UpdateStatus(String),
    UpdateProgress {
        downloaded: u64,
        total: Option<u64>,
    },
    /// A background update check failed; this is informational and must not turn
    /// the task status bar into an error.
    UpdateCheckFailed(String),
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
}

#[derive(Clone, Default)]
struct PendingSecrets {
    password: String,
    beta_password: String,
    guard_code: String,
}

#[derive(Clone)]
struct Selection {
    id: String,
    name: String,
    app_id: u32,
    login_hint: LoginHint,
    install_dir: PathBuf,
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
    /// Unfinished install journals found on disk, keyed by target directory.
    pending_recoveries: Vec<RecoveryState>,
    staged_update: Option<PathBuf>,
    /// Install the prepared update as soon as the active task and queue settle.
    pending_update_after_tasks: bool,
    /// A download-and-verify pass is already running. Clicking the button again
    /// must not start a second download or write a second update session.
    update_check_in_flight: bool,
}

/// Load journals that still need an operator decision. A terminal journal is
/// evidence of work the installer already finished; it must not keep a task in
/// the recovery state after the queue has been resolved. Keeping it while the
/// queue still has the gate set preserves a retry path for a failed queue write.
fn load_pending_recoveries(root: &Path, queue: &TaskQueue) -> Vec<RecoveryState> {
    let mut states = crate::installer::read_recovery_markers(root).unwrap_or_else(|error| {
        tracing::warn!(%error, "failed to read recovery journals");
        Vec::new()
    });
    states.retain(|state| {
        if state.phase != InstallPhase::Completed {
            return true;
        }
        let still_gated = queue.tasks().iter().any(|task| {
            task.recovery_required && task.install_dir == state.target_dir
        });
        if !still_gated {
            match crate::installer::recovery_marker_path(root, &state.session_id) {
                Ok(path) => {
                    if let Err(error) = std::fs::remove_file(&path) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            tracing::warn!(%error, path = %path.display(), "failed to retire a stale recovery journal");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "invalid session in a recovery journal"),
            }
        }
        still_gated
    });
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
        let pending_recoveries =
            load_pending_recoveries(&paths.staging_dir().join(".recovery"), &queue);
        Ok(Self {
            paths,
            settings: loaded.settings,
            i18n,
            catalog,
            queue,
            credential_store,
            selection: None,
            pending_secrets: BTreeMap::new(),
            stop: Arc::new(AtomicBool::new(false)),
            revision: 0,
            queue_quarantine: quarantine,
            pending_recoveries,
            staged_update: None,
            pending_update_after_tasks: false,
            update_check_in_flight: false,
        })
    }

    /// A task whose target still has an unfinished journal must not be retried
    /// blindly: the journal, not the queue, knows whether `.previous` is parked.
    fn recovery_for(&self, install_dir: &std::path::Path) -> Option<&RecoveryState> {
        self.pending_recoveries
            .iter()
            .find(|state| state.target_dir == install_dir)
    }

    fn recovery_for_task(&self, task: &Task) -> Option<&RecoveryState> {
        self.pending_recoveries.iter().find(|state| {
            state.target_dir == task.install_dir
                && (state.app_id == task.app_id || task.recovery_required)
        })
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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
                if app_id == 0 {
                    bail!("App ID must be greater than zero");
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
                }
                let mut queued =
                    Task::new(id.clone(), app_id, name, kind, install_dir, now_seconds());
                queued.options = options;
                queued.staging_dir = self.paths.staging_dir().join(format!("{app_id}-{id}"));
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
                    bail!(
                        "任务目录仍有未完成的安装恢复记录，请先处理恢复再重试：{}",
                        task.install_dir.display()
                    );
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
                let root = self.paths.staging_dir().join(".recovery");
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
                        return Err(error).with_context(|| {
                            format!(
                                "failed to remove temporary task directory {}",
                                script_dir.display()
                            )
                        });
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
                    message: format!("已清理 {cleared} 条元数据缓存"),
                    error: false,
                });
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
                        Ok(_) => BackendEvent::Notice {
                            message: success_text,
                            error: false,
                        },
                        Err(error) => BackendEvent::Notice {
                            message: format!("{failure_prefix}: {error:#}"),
                            error: true,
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
                let checking_text = self.i18n.t("update.checking").to_string();
                let downloading_text = self.i18n.t("update.downloading").to_string();
                let verifying_text = self.i18n.t("update.verifying").to_string();
                if download {
                    let _ = tx.send(BackendEvent::UpdateStatus(checking_text));
                }
                std::thread::spawn(move || {
                    let status_tx = tx.clone();
                    let progress_tx = tx.clone();
                    let last_percent = Arc::new(Mutex::new(None::<u64>));
                    let result = Runtime::new()
                        .context("failed to create Tokio runtime")
                        .and_then(|runtime| {
                            runtime.block_on(async {
                                let client =
                                    GitHubClient::with_proxy(repository, proxy_url.as_deref())
                                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                                let release = client
                                    .release_for_channel(channel)
                                    .await
                                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                                if !download {
                                    return Ok((release.tag_name, None));
                                }
                                let _ = status_tx
                                    .send(BackendEvent::UpdateStatus(downloading_text.clone()));
                                // A download without a verified checksum, an
                                // atomic replacement and a helper hand-off would
                                // corrupt the running EXE, so it is prepared here
                                // and only published by the helper process.
                                let progress = move |done: u64, total: u64| {
                                    let total = (total > 0).then_some(total);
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
                                )
                                .await
                                .map_err(|error| anyhow::anyhow!("{error}"))?;
                                let _ = status_tx
                                    .send(BackendEvent::UpdateStatus(verifying_text.clone()));
                                let mut session = crate::updater::UpdateSession::new(
                                    &data_dir,
                                    &downloaded,
                                    &exe,
                                )
                                .map_err(|error| anyhow::anyhow!("{error}"))?;
                                let store = crate::updater::SessionStore::new(&data_dir);
                                store
                                    .save(&session)
                                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                                session.touch();
                                Ok((release.tag_name, Some(downloaded.path)))
                            })
                        });
                    let event = match result {
                        Ok((version, None)) => BackendEvent::Updates(version),
                        Ok((version, Some(path))) => BackendEvent::UpdateReady {
                            version,
                            path,
                            session_path: crate::updater::SessionStore::new(&data_dir)
                                .path()
                                .to_path_buf(),
                        },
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
            Command::PersistSettings => {
                save_settings(&self.paths.settings_file(), &self.settings)
                    .context("failed to persist settings")?;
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
        let secrets = self.pending_secrets.remove(&task.id).unwrap_or_default();
        let store = self.credential_store.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let staging_root = self.paths.staging_dir();
        let event_tx = tx.clone();
        let task_id = task.id.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Runtime::new()
                    .context("failed to create Tokio runtime")
                    .and_then(|runtime| {
                        runtime.block_on(run_one(
                            &manager,
                            &store,
                            &task,
                            secrets,
                            staging_root,
                            stop,
                            event_tx.clone(),
                        ))
                    })
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("task worker panicked")));
            let (status, error) = match result {
                Ok(()) => (TaskStatus::Completed, None),
                Err(error) => {
                    let message = redact(&format!("{error:#}"));
                    let status = if message.to_ascii_lowercase().contains("stopped") {
                        TaskStatus::Stopped
                    } else {
                        TaskStatus::Failed
                    };
                    (status, Some(message))
                }
            };
            // A worker must always publish a terminal event; otherwise the queue
            // stays blocked on an active task that no longer exists.
            let _ = event_tx.send(BackendEvent::Finished {
                id: task_id,
                status,
                error,
            });
        });
        self.touch();
        Ok(())
    }

    fn finish(
        &mut self,
        id: &str,
        status: TaskStatus,
        tx: &mpsc::Sender<BackendEvent>,
    ) -> Result<()> {
        if let Some(task) = self.queue.tasks().iter().find(|task| task.id == id) {
            if task.status != TaskStatus::Finalizing {
                self.queue
                    .transition(id, TaskStatus::Finalizing, now_seconds())?;
            }
        }
        self.queue.transition(id, status, now_seconds())?;
        self.touch();
        self.launch_next(tx)
    }

    fn can_start(&self) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            selection.app_id > 0
                && !selection.install_dir.as_os_str().is_empty()
                && !self.queue.has_unfinished_app(selection.app_id)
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
            bail!("安装目录必须是绝对路径：{}", directory.display());
        }
        self.settings
            .install_overrides
            .insert(app_id.to_string(), directory);
        save_settings(&self.paths.settings_file(), &self.settings)
            .context("failed to persist the install directory")?;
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
            bail!("App {app_id} 是内置精选条目，不能删除");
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

async fn run_one(
    manager: &SteamcmdManager,
    store: &CredentialStore,
    task: &Task,
    secrets: PendingSecrets,
    staging_root: PathBuf,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<BackendEvent>,
) -> Result<()> {
    let PendingSecrets {
        password,
        beta_password,
        guard_code,
    } = secrets;
    let log_dir = task.log_path.parent().context("task log parent")?;
    let mut log = TaskLogWriter::create(log_dir, &task.id)?;
    log.write_line(&format!(
        "{APP_NAME} {VERSION}: task {} started for App {}",
        task.id, task.app_id
    ))?;
    let log = Arc::new(Mutex::new(log));
    let log_for_events = log.clone();
    let event_tx = tx.clone();
    let last_percent = Arc::new(Mutex::new(None::<f64>));
    let last_speed_sample = Arc::new(Mutex::new(None::<(std::time::Instant, u64)>));
    // Every event carries the owning task id so a late event from a finished
    // task can never be applied to the next task in the queue.
    let event_task_id = task.id.clone();
    // This is an advisory hint. install_server remains authoritative for the
    // Verifying -> Finalizing -> Completed transition and recovery journal.
    let events = EventForwarder::new(move |event| match event {
        ProcessEvent::Line { text, .. } => {
            let safe = redact(&text);
            if let Ok(mut writer) = log_for_events.lock() {
                let _ = writer.write_line(&safe);
            }
            let _ = event_tx.send(BackendEvent::Line {
                id: event_task_id.clone(),
                text: safe,
            });
        }
        ProcessEvent::Progress(progress) => {
            let mut previous = last_percent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let raw_percent = progress.monotonic_percent(*previous);
            *previous = raw_percent;
            let percent = raw_percent.map(|value| value as f32);
            drop(previous);
            let downloaded_bytes = (progress.downloaded_mb.max(0.0) * 1024.0 * 1024.0) as u64;
            let speed_bytes_per_second = last_speed_sample
                .lock()
                .map(|mut sample| {
                    let now = std::time::Instant::now();
                    let speed = sample.and_then(|(previous_at, previous_bytes)| {
                        let elapsed = now.duration_since(previous_at).as_secs_f64();
                        (elapsed >= 0.2 && downloaded_bytes >= previous_bytes).then_some(
                            ((downloaded_bytes - previous_bytes) as f64 / elapsed) as u64,
                        )
                    });
                    *sample = Some((now, downloaded_bytes));
                    speed
                })
                .unwrap_or(None);
            let _ = event_tx.send(BackendEvent::Progress {
                id: event_task_id.clone(),
                progress: TaskProgress {
                    phase: "downloading".into(),
                    percent,
                    downloaded_bytes: Some(downloaded_bytes),
                    total_bytes: progress
                        .total_mb
                        .map(|mb| (mb.max(0.0) * 1024.0 * 1024.0) as u64),
                    speed_bytes_per_second,
                    last_progress_at: Some(now_seconds()),
                    message: None,
                },
            });
        }
        ProcessEvent::State(state) => {
            let next = match state {
                crate::process::SteamcmdState::Downloading => Some(TaskStatus::Downloading),
                crate::process::SteamcmdState::Verifying => Some(TaskStatus::Verifying),
                crate::process::SteamcmdState::Finalizing => Some(TaskStatus::Finalizing),
                _ => None,
            };
            if let Some(next) = next {
                let _ = event_tx.send(BackendEvent::Stage {
                    id: event_task_id.clone(),
                    status: next,
                });
            }
        }
        ProcessEvent::Error { message, .. } => {
            let safe = redact(&message);
            if let Ok(mut writer) = log_for_events.lock() {
                let _ = writer.write_line(&safe);
            }
            let _ = event_tx.send(BackendEvent::Line {
                id: event_task_id.clone(),
                text: safe,
            });
        }
        _ => {}
    });
    let _ = tx.send(BackendEvent::Stage {
        id: task.id.clone(),
        status: TaskStatus::Downloading,
    });
    // Prefer the task's in-memory password. The provider is a fallback that
    // reads matching DPAPI credentials only if SteamCMD prompts again.
    let password_provider = if task.options.anonymous || !password.is_empty() {
        None
    } else {
        let store = store.clone();
        let expected = task
            .options
            .username
            .clone()
            .context("account username is missing")?;
        Some(Arc::new(move || -> Result<String> {
            let credentials = store
                .load()
                .context("failed to load saved credentials")?
                .ok_or_else(|| anyhow::anyhow!("saved credentials were removed"))?;
            if credentials.username != expected || credentials.password.is_empty() {
                bail!("saved credentials do not match the task username");
            }
            Ok(credentials.password)
        }) as Arc<dyn Fn() -> Result<String> + Send + Sync>)
    };
    let task_directory = log_dir.join(format!("script-{}", task.id));
    let result = crate::installer::install_server(
        manager,
        InstallRequest {
            app_id: task.app_id,
            target_dir: task.install_dir.clone(),
            staging_root,
            anonymous: task.options.anonymous,
            username: task.options.username.clone(),
            beta_branch: task.options.beta_branch.clone(),
            beta_password: (!beta_password.is_empty()).then_some(beta_password),
            steam_guard_code: (!guard_code.is_empty()).then_some(guard_code),
            password: (!password.is_empty()).then_some(password),
            password_provider,
            stop_requested: Some(stop),
            task_directory: Some(task_directory),
            events: Some(events),
        },
    )
    .await;
    match result {
        Ok(summary) => {
            let mut log = log.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            log.write_line(&format!(
                "installation completed; preserved configs: {}, conflicts: {}",
                summary.preserved.len(),
                summary.conflicts.len()
            ))?;
            if let Some(marker) = &summary.recovery_marker {
                log.write_line(&format!("recovery marker: {}", marker.display()))?;
            }
            Ok(())
        }
        Err(error) => {
            let mut log = log.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            log.write_line(&format!("installation failed: {error:#}"))?;
            Err(error)
        }
    }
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
                LoginHint::Unknown => "—",
            }
            .into(),
            version: match catalog.latest_build(entry.app_id) {
                Some((build, _)) => format!("build {build}").into(),
                None => i18n.t("version.unknown").into(),
            },
            featured: !entry.custom,
            favorite: settings.favorites.contains(&entry.app_id),
            verified: entry.windows_verified,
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
        install_update: text("action.install_update"),
        quit_and_install_update: text("action.quit_and_install_update"),
        update_confirm_title: text("update.confirm_title"),
        update_confirm_body: text("update.confirm_body"),
        update_wait_task: text("update.wait_task"),
        update_stop_all: text("update.stop_all"),
        update_cancel: text("update.cancel"),
        export_diagnostics: text("settings.diagnostics"),
        quit_app: text("action.quit_app"),
        view_logs: text("action.view_logs"),
        no_logs: text("task.no_logs"),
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
                retryable: task.status.is_terminal()
                    && task.status != TaskStatus::Completed
                    && recovery.is_none(),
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
                        old.app_id != new.app_id || old.version != new.version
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
        ui.set_selected_login_hint(
            match selection.login_hint {
                LoginHint::Anonymous => state.i18n.t("task.anonymous"),
                LoginHint::Account => state.i18n.t("task.account"),
                LoginHint::Unknown => "—",
            }
            .into(),
        );
        ui.set_install_dir(selection.install_dir.display().to_string().into());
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
    let before = state.settings.clone();
    let result = apply_settings_values(ui, state);
    if result.is_err() {
        state.settings = before;
        set_dark(ui, &state.settings);
    }
    result
}

fn apply_settings_values(ui: &MainWindow, state: &mut AppState) -> Result<()> {
    state.settings.auto_update = ui.get_auto_update();
    state.settings.update_channel = match ui.get_update_channel() {
        1 => UpdateChannel::Preview,
        _ => UpdateChannel::Stable,
    };
    state.settings.save_username = ui.get_save_username();
    let theme = match ui.get_theme_mode() {
        1 => Theme::Dark,
        2 => Theme::Light,
        _ => Theme::System,
    };
    state.settings.theme = theme;
    state.settings.language = match ui.get_language_mode() {
        1 => "en-US".to_string(),
        _ => "zh-CN".to_string(),
    };
    state.settings.steamcmd_source = match ui.get_steamcmd_source() {
        1 => SteamCmdSource::Manual,
        _ => SteamCmdSource::Managed,
    };
    let manual_path = ui.get_manual_steamcmd_path().to_string();
    let manual_path = manual_path.trim();
    state.settings.steamcmd_path = if manual_path.is_empty() {
        None
    } else {
        let path = PathBuf::from(manual_path);
        if !path.is_absolute() {
            bail!("SteamCMD 路径必须是绝对路径：{manual_path}");
        }
        if !path.is_file() {
            bail!("SteamCMD 路径不存在或不是文件：{manual_path}");
        }
        Some(path)
    };
    if state.settings.steamcmd_source == SteamCmdSource::Manual
        && state.settings.steamcmd_path.is_none()
    {
        bail!("选择手动模式时需要填写 steamcmd.exe 的完整路径");
    }
    let servers_root = ui.get_servers_root().to_string();
    let servers_root = servers_root.trim();
    state.settings.servers_root = if servers_root.is_empty() {
        None
    } else {
        let path = PathBuf::from(servers_root);
        if !path.is_absolute() {
            bail!("服务端根目录必须是绝对路径：{servers_root}");
        }
        Some(path)
    };
    let proxy_url = ui.get_proxy_url().to_string();
    state.settings.proxy_url = if proxy_url.trim().is_empty() {
        None
    } else {
        let value = proxy_url.trim();
        validate_proxy_url(value).map_err(|error| anyhow::anyhow!("代理地址无效：{error}"))?;
        Some(value.to_string())
    };
    set_dark(ui, &state.settings);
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
fn open_path(ui: &MainWindow, path: &std::path::Path) {
    if let Err(error) = shell::open_folder(path) {
        tracing::warn!(
            path = %path.display(),
            %error,
            context = %shell::context(),
            "shell open refused"
        );
        report_open_failure(ui, &error.to_string(), path);
    }
}

/// Report a refused open with the path in hand.
///
/// `ERROR_ACCESS_DENIED` from `ShellExecuteEx` says nothing about *which* path
/// was meant and nothing about the host that refused it, so the notice carries
/// the path, copies it for pasting into an editor, and the log line carries the
/// process context (`shell::context`).
fn report_open_failure(ui: &MainWindow, error: &str, path: &std::path::Path) {
    let copied = shell::copy_text(&path.display().to_string());
    let message = if copied {
        format!("打开失败：{error}｜路径已复制到剪贴板：{}", path.display())
    } else {
        format!("打开失败：{error}｜路径：{}", path.display())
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
fn open_logs(ui: &MainWindow, logs_dir: &std::path::Path) {
    let app_log = logs_dir.join("app.log");
    let mut first_failure = None;
    if app_log.is_file() {
        match shell::open_file(&app_log) {
            Ok(()) => {
                ui.set_notice(format!("已打开日志：{}", app_log.display()).into());
                return;
            }
            Err(error) => {
                tracing::warn!(path = %app_log.display(), %error, "log open refused");
                first_failure = Some(error.to_string());
            }
        }
    }
    match shell::open_folder(logs_dir) {
        Ok(()) => ui.set_notice(format!("已打开日志目录：{}", logs_dir.display()).into()),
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
            report_open_failure(ui, &combined, subject);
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
    let paths = DataPaths::from_executable(std::env::current_exe()?);
    let fresh_install = !paths.settings_file().exists();
    let expired_logs = cleanup_old_logs(&paths.logs_dir(), TASK_LOG_RETENTION).unwrap_or(0);
    init_logging(&paths);
    tracing::info!(version = VERSION, "application starting");
    if expired_logs > 0 {
        tracing::info!(count = expired_logs, "removed expired task logs");
    }
    // A successful update leaves its helper's old image next to the program
    // file; only a launch without that process can delete it.
    let removed_backups = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .map(|dir| crate::updater::cleanup_stale_backups(&dir))
        .unwrap_or(0);
    if removed_backups > 0 {
        tracing::info!(count = removed_backups, "removed stale update backups");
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
    if let Ok(Some(session)) = crate::updater::SessionStore::new(&paths.data_dir()).load() {
        if session.phase == crate::updater::UpdatePhase::HealthChecking {
            if let Err(error) =
                crate::updater::mark_ready(&paths.updater_dir().join("update-session.json"))
            {
                tracing::warn!(%error, "failed to write the update ready marker");
            }
        }
    }
    ui.set_version(VERSION.into());
    set_dark(&ui, &state.settings);
    ui.set_theme_mode(match state.settings.theme {
        Theme::Dark => 1,
        Theme::Light => 2,
        Theme::System => 0,
    });
    ui.set_auto_update(state.settings.auto_update);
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
                    BackendEvent::Finished { id, status, error } => {
                        if let Err(failure) = state.finish(&id, status, &events) {
                            let _ = events.send(BackendEvent::Notice {
                                message: format!("{failure:#}"),
                                error: true,
                            });
                        }
                        if let Some(error) = error {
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
                            if let Err(error) = state.catalog.save(&state.paths) {
                                tracing::warn!(%error, "failed to persist the version cache");
                            }
                            let text = if failed == 0 {
                                format!("版本信息已更新（{fetched} 个服务端）")
                            } else {
                                format!("版本信息已更新 {fetched} 个，{failed} 个暂时取不到")
                            };
                            ui.set_notice(text.into());
                        } else if failed > 0 {
                            ui.set_notice("版本信息暂时取不到，已保留上次结果".into());
                        }
                        state.touch();
                    }
                    BackendEvent::Updates(version) => {
                        let text = state
                            .i18n
                            .format("notice.latest_release", &[("version", &version)]);
                        ui.set_updater_progress(0.0);
                        ui.set_updater_state(text.as_str().into());
                        ui.set_notice(text.into());
                    }
                    BackendEvent::UpdateStatus(status) => {
                        ui.set_updater_state(status.into());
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
                    }
                }
            }
            let lines = logs.lock().map(|lines| lines.clone()).unwrap_or_default();
            if let Ok(state) = state.lock() {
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
            let _ = save_settings(&state.paths.settings_file(), &state.settings);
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
        let _ = save_settings(&state.paths.settings_file(), &state.settings);
        state.touch();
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
            let _ = save_settings(&state.paths.settings_file(), &state.settings);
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

        let mut settings = state.settings.clone();
        if !settings.favorites.remove(&app_id) {
            settings.favorites.insert(app_id);
        }
        if let Err(error) = save_settings(&state.paths.settings_file(), &settings) {
            ui.set_notice(format!("收藏保存失败：{error}").into());
            return;
        }
        state.settings = settings;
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
            report_open_failure(&ui, &error.to_string(), &task.log_path);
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
        let (app_id, initial) = {
            let Ok(state) = state.lock() else { return };
            let Some(selection) = state.selection.clone() else {
                ui.set_notice("先在上方选择一个服务端，再选择安装目录。".into());
                return;
            };
            let initial = selection
                .install_dir
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| state.settings.servers_root(&state.paths));
            (selection.app_id, initial)
        };
        let state = state.clone();
        let handle = ui.as_weak();
        let dialog = std::thread::Builder::new()
            .name("pick-install-dir".into())
            .spawn(move || {
                let Some(picked) = shell::pick_folder("选择服务端安装目录", Some(&initial))
                else {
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
                    ui.set_notice(format!("安装目录已保存：{}", picked.display()).into());
                });
            });
        if let Err(error) = dialog {
            tracing::warn!(%error, "failed to start the folder picker");
            ui.set_notice("无法打开目录选择窗口，请直接粘贴完整路径。".into());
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
            ui.set_notice("先选择一个服务端，再填写安装目录。".into());
            return;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            ui.set_notice("安装目录不能为空。".into());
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
        ui.set_notice(format!("安装目录已保存：{}", directory.display()).into());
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
        let dialog = std::thread::Builder::new()
            .name("pick-servers-root".into())
            .spawn(move || {
                let Some(picked) = shell::pick_folder("选择服务端根目录", Some(&initial))
                else {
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
        let (executable, fallback) = {
            let Ok(state) = state.lock() else { return };
            let dir = state.settings.steamcmd_dir(&state.paths);
            let fallback = if dir.exists() {
                dir.clone()
            } else {
                state.paths.data_dir()
            };
            (state.settings.steamcmd_path.clone(), fallback)
        };
        // "打开所在目录" should land on the file itself when it exists, which is
        // what the shell's reveal verb does; otherwise show the folder.
        let revealed = executable
            .as_deref()
            .filter(|path| path.is_file())
            .is_some_and(|path| shell::reveal_path(path).is_ok());
        if !revealed {
            open_path(&ui, &fallback);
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
        let dialog = std::thread::Builder::new()
            .name("pick-steamcmd".into())
            .spawn(move || {
                let Some(picked) = shell::pick_file("选择 steamcmd.exe", Some(&initial)) else {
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
        let target = {
            let Ok(state) = state.lock() else { return };
            if ui.get_page() == 2 {
                state.settings.servers_root(&state.paths)
            } else {
                let Some(selection) = &state.selection else {
                    ui.set_notice("尚未选择服务端。".into());
                    return;
                };
                selection.install_dir.clone()
            }
        };
        if !target.exists() {
            ui.set_notice(format!("该服务端还没有安装到 {}。", target.display()).into());
            return;
        }
        open_path(&ui, &target);
    });
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_open_log_dir(move || {
        let Some(ui) = weak.upgrade() else { return };
        let target = {
            let Ok(state) = state.lock() else { return };
            state.paths.logs_dir()
        };
        let _ = std::fs::create_dir_all(&target);
        open_logs(&ui, &target);
    });
    let tx = command_tx.clone();
    ui.on_refresh_versions(move || {
        let _ = tx.send(Command::RefreshVersions { force: true });
    });
    let tx = command_tx.clone();
    ui.on_clear_catalog_cache(move || {
        let _ = tx.send(Command::ClearCatalogCache);
    });
    let tx = command_tx.clone();
    ui.on_test_proxy(move || {
        let _ = tx.send(Command::TestProxy);
    });
    let tx = command_tx.clone();
    ui.on_export_diagnostics(move || {
        let _ = tx.send(Command::ExportDiagnostics);
    });
    let tx = command_tx.clone();
    let state = state_arc.clone();
    let weak = ui.as_weak();
    ui.on_check_updates(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_update_ready() {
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
            return;
        }
        // The first click prepares a verified update. Once ready, the same
        // action asks how to handle active work before starting the helper.
        let _ = tx.send(Command::CheckUpdates { download: true });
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

    let _state = state_arc.clone();
    let state = state_arc.clone();
    let weak = ui.as_weak();
    let tray_for_settings = tray_handle.clone();
    // Settings apply on change: there is no 保存设置 button any more, so every
    // control commits itself and a failed validation only reports in the hint line.
    ui.on_settings_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = state.lock() else { return };
        if let Err(error) = apply_settings_from_ui(&ui, &mut state) {
            ui.set_settings_hint(redact(&format!("{error:#}")).into());
            ui.set_notice(redact(&format!("{error:#}")).into());
            return;
        }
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
        let settings_result = save_settings(&state.paths.settings_file(), &state.settings);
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
        let settings_ok = settings_result.is_ok();
        let saved_text = state.i18n.t("settings.saved").to_string();
        let failed_text = state.i18n.t("settings.save_failed").to_string();
        let notice = match (settings_result, credential_result) {
            (Ok(()), Ok(_)) => saved_text.clone(),
            (Ok(()), Err(error)) => {
                format!("{saved_text}（凭据未写入：{error:#}）")
            }
            (Err(error), _) => format!("{failed_text}: {error:#}"),
        };
        // Language and paths only take effect once the settings were persisted;
        // applying them before a failed write would silently diverge from disk.
        if settings_ok {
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
        state.settings.theme = match mode {
            1 => Theme::Dark,
            2 => Theme::Light,
            _ => Theme::System,
        };
        set_dark(&ui, &state.settings);
        let _ = save_settings(&state.paths.settings_file(), &state.settings);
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
        if let Err(error) = apply_settings_from_ui(&ui, &mut state) {
            ui.set_setup_hint(redact(&format!("{error:#}")).into());
            return;
        }
        // The first-run overlay is part of the main window's UI tree. It is
        // hidden rather than removed, so finish must close only that overlay.
        // Persist the choice as a best-effort marker; an unwritable settings
        // file must not trap the operator in the guide.
        state.settings.setup_complete = true;
        let save_error = save_settings(&state.paths.settings_file(), &state.settings).err();
        ui.set_setup_open(false);
        ui.set_setup_hint("".into());
        let message = match save_error {
            Some(error) => format!("设置保存失败：{error}"),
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
                        message: "命令处理失败，请重启应用".into(),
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
        if let Some(warning) = state.catalog.warning() {
            ui.set_notice(warning.into());
        }
        if let Some(backup) = state.queue_quarantine.take() {
            ui.set_notice(
                format!(
                    "任务队列文件已损坏，已隔离到 {} 并新建空队列",
                    backup.display()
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
        // Auto-update is an explicit setting, so it must actually run at startup.
        // It is throttled to once per day and only checks the version; installing
        // still requires the verified download path.
        if state.settings.auto_update {
            let last = state.settings.last_catalog_refresh.unwrap_or(0);
            let now = now_seconds();
            if now.saturating_sub(last) >= 24 * 60 * 60 {
                let _ = command_tx.send(Command::CheckUpdates { download: false });
                state.settings.last_catalog_refresh = Some(now);
                let _ = save_settings(&state.paths.settings_file(), &state.settings);
            }
        }
        // Version information is a cache, so the startup sweep only asks for
        // entries that are missing a build id or are older than the cache window.
        let _ = command_tx.send(Command::RefreshVersions { force: false });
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
        let _ = save_settings(&state.paths.settings_file(), &state.settings);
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
}
