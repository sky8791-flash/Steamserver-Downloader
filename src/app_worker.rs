//! Background execution of one queued SteamCMD task.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};

use anyhow::{bail, Context, Result};

use crate::credentials::CredentialStore;
use crate::installer::InstallRequest;
use crate::logging::{redact, TaskLogWriter};
use crate::process::ProcessEvent;
use crate::steamcmd::{EventForwarder, SteamcmdManager};
use crate::tasks::{now_seconds, Task, TaskProgress, TaskStatus};
use crate::{APP_NAME, VERSION};

use super::BackendEvent;

#[derive(Clone, Default)]
pub(super) struct PendingSecrets {
    pub(super) password: String,
    pub(super) beta_password: String,
    pub(super) guard_code: String,
}

pub(super) struct WorkerJob {
    pub(super) manager: SteamcmdManager,
    pub(super) store: CredentialStore,
    pub(super) task: Task,
    pub(super) secrets: PendingSecrets,
    pub(super) staging_root: PathBuf,
    pub(super) estimated_bytes: Option<u64>,
    pub(super) stop: Arc<AtomicBool>,
}

pub(super) async fn run_one(job: WorkerJob, tx: mpsc::Sender<BackendEvent>) -> Result<()> {
    let WorkerJob {
        manager,
        store,
        task,
        secrets,
        staging_root,
        estimated_bytes,
        stop,
    } = job;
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
    let event_task_id = task.id.clone();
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
    let script_directory_to_clean = task_directory.clone();
    let result = crate::installer::install_server(
        &manager,
        InstallRequest {
            app_id: task.app_id,
            target_dir: task.install_dir.clone(),
            staging_root,
            estimated_bytes,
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
            drop(log);
            if let Err(error) = std::fs::remove_dir_all(&script_directory_to_clean) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        %error,
                        path = %script_directory_to_clean.display(),
                        "failed to remove completed task's script directory"
                    );
                }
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
