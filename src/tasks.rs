//! Pure task state machine and single-flight persistent queue.
//!
//! Transitions are explicit and side-effect free. The queue persists only
//! after successful mutations; a resumed active task is marked interrupted so
//! an operator can deliberately retry or clean up retained directories.

use crate::config::{atomic_write, DataPaths};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Minimum percentage movement before `update_progress` rewrites `tasks.json`.
/// SteamCMD prints a progress line per chunk; persisting each one turned a large
/// download into a continuous write+fsync stream for no visible gain.
const PROGRESS_PERSIST_STEP: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Preparing,
    Downloading,
    Verifying,
    Finalizing,
    Completed,
    Failed,
    Stopped,
    Interrupted,
}

impl TaskStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Downloading | Self::Verifying | Self::Finalizing
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Stopped | Self::Interrupted
        )
    }

    pub fn is_pending(self) -> bool {
        self == Self::Queued
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use TaskStatus::*;
        matches!(
            (self, next),
            (Queued, Preparing)
                | (Queued, Failed)
                | (Preparing, Downloading)
                | (Downloading, Verifying | Finalizing)
                | (Verifying, Finalizing)
                | (Finalizing, Completed)
                | (
                    Preparing | Downloading | Verifying | Finalizing,
                    Failed | Stopped | Interrupted
                )
        )
    }

    pub fn transition(self, next: Self) -> Result<Self, TransitionError> {
        if self == next {
            return Ok(self);
        }
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(TransitionError {
                from: self,
                to: next,
            })
        }
    }

    /// Resume cannot silently resurrect a process that no longer exists.
    /// Active states are converted to Interrupted on disk load.
    pub fn recover_on_startup(self) -> Self {
        if self.is_active() {
            Self::Interrupted
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid task transition from {from:?} to {to:?}")]
pub struct TransitionError {
    pub from: TaskStatus,
    pub to: TaskStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Install,
    Update,
    Verify,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskOptions {
    pub login_mode: String,
    pub username: Option<String>,
    pub beta_branch: Option<String>,
    pub anonymous: bool,
    pub preserve_user_config: bool,
    /// Reserved for a future DepotDownloader backend, disabled in v0.1.
    pub depot_selection: Option<Vec<String>>,
    pub build_id_lock: Option<u64>,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            login_mode: "anonymous".into(),
            username: None,
            beta_branch: None,
            anonymous: true,
            preserve_user_config: true,
            depot_selection: None,
            build_id_lock: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskProgress {
    pub phase: String,
    pub percent: Option<f32>,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_second: Option<u64>,
    pub last_progress_at: Option<u64>,
    pub message: Option<String>,
}

impl Default for TaskProgress {
    fn default() -> Self {
        Self {
            phase: "waiting".into(),
            percent: None,
            downloaded_bytes: None,
            total_bytes: None,
            speed_bytes_per_second: None,
            last_progress_at: None,
            message: None,
        }
    }
}

// `percent` is an `f32`, so `Eq` cannot be derived. Progress never carries a
// NaN payload and the queue only compares tasks structurally, so the marker
// trait is stated explicitly instead of dropping `Eq` from `Task`.
impl Eq for TaskProgress {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub app_id: u32,
    pub name: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub install_dir: PathBuf,
    pub staging_dir: PathBuf,
    pub previous_dir: Option<PathBuf>,
    pub log_path: PathBuf,
    pub options: TaskOptions,
    pub progress: TaskProgress,
    pub error: Option<String>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub recovery_required: bool,
    /// Retained recovery paths must never be deleted automatically.
    pub recovery_paths: Vec<PathBuf>,
}

impl Default for Task {
    fn default() -> Self {
        Self {
            id: String::new(),
            app_id: 0,
            name: String::new(),
            kind: TaskKind::Install,
            status: TaskStatus::Queued,
            install_dir: PathBuf::new(),
            staging_dir: PathBuf::new(),
            previous_dir: None,
            log_path: PathBuf::new(),
            options: TaskOptions::default(),
            progress: TaskProgress::default(),
            error: None,
            created_at: 0,
            started_at: None,
            finished_at: None,
            recovery_required: false,
            recovery_paths: Vec::new(),
        }
    }
}

impl Task {
    pub fn new(
        id: impl Into<String>,
        app_id: u32,
        name: impl Into<String>,
        kind: TaskKind,
        install_dir: PathBuf,
        created_at: u64,
    ) -> Self {
        let staging_dir = install_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".staging")
            .join(format!("{app_id}"));
        Self::from_parts(id, app_id, name, kind, install_dir, created_at, staging_dir)
    }

    /// Construct a task with the same explicit staging root used by the
    /// executor. The task ID prevents distinct attempts for one App ID from
    /// sharing a staging directory.
    pub fn with_staging_root(
        id: impl Into<String>,
        app_id: u32,
        name: impl Into<String>,
        kind: TaskKind,
        install_dir: PathBuf,
        created_at: u64,
        staging_root: impl Into<PathBuf>,
    ) -> Self {
        let id = id.into();
        let staging_dir = staging_root.into().join(format!("{app_id}-{id}"));
        Self::from_parts(id, app_id, name, kind, install_dir, created_at, staging_dir)
    }

    fn from_parts(
        id: impl Into<String>,
        app_id: u32,
        name: impl Into<String>,
        kind: TaskKind,
        install_dir: PathBuf,
        created_at: u64,
        staging_dir: PathBuf,
    ) -> Self {
        Self {
            id: id.into(),
            app_id,
            name: name.into(),
            kind,
            status: TaskStatus::Queued,
            install_dir,
            staging_dir,
            previous_dir: None,
            log_path: PathBuf::new(),
            options: TaskOptions::default(),
            progress: TaskProgress::default(),
            error: None,
            created_at,
            started_at: None,
            finished_at: None,
            recovery_required: false,
            recovery_paths: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), TaskValidationError> {
        if self.id.trim().is_empty() {
            return Err(TaskValidationError::EmptyId);
        }
        if !is_valid_app_id(self.app_id) {
            return Err(TaskValidationError::InvalidAppId);
        }
        if self.name.trim().is_empty() {
            return Err(TaskValidationError::MissingInstallDetails);
        }
        validate_task_path(&self.install_dir)?;
        validate_task_path(&self.staging_dir)?;
        if paths_overlap(&self.install_dir, &self.staging_dir) {
            return Err(TaskValidationError::InvalidStagingPath);
        }
        if let Some(previous) = &self.previous_dir {
            validate_task_path(previous)?;
            if paths_overlap(previous, &self.install_dir)
                || paths_overlap(previous, &self.staging_dir)
            {
                return Err(TaskValidationError::InvalidStagingPath);
            }
        }
        Ok(())
    }

    pub fn transition(&mut self, next: TaskStatus, now: u64) -> Result<(), TransitionError> {
        self.status = self.status.transition(next)?;
        if next == TaskStatus::Preparing {
            self.started_at.get_or_insert(now);
            self.progress.phase = "preparing".into();
        }
        if next.is_terminal() {
            self.finished_at = Some(now);
            self.progress.phase = match next {
                TaskStatus::Completed => "completed".into(),
                TaskStatus::Failed => "failed".into(),
                TaskStatus::Stopped => "stopped".into(),
                TaskStatus::Interrupted => "interrupted".into(),
                _ => unreachable!("terminal status expected"),
            };
            if next == TaskStatus::Interrupted {
                self.recovery_required = true;
            }
        } else {
            self.progress.phase = match next {
                TaskStatus::Queued => "queued",
                TaskStatus::Preparing => "preparing",
                TaskStatus::Downloading => "downloading",
                TaskStatus::Verifying => "verifying",
                TaskStatus::Finalizing => "finalizing",
                _ => unreachable!(),
            }
            .into();
        }
        Ok(())
    }

    pub fn fail(&mut self, message: impl Into<String>, now: u64) -> Result<(), TransitionError> {
        self.error = Some(message.into());
        self.transition(TaskStatus::Failed, now)
    }

    pub fn stop(&mut self, now: u64) -> Result<(), TransitionError> {
        self.transition(TaskStatus::Stopped, now)
    }

    pub fn mark_recovery_required(&mut self) {
        self.recovery_required = true;
    }

    /// Mark only after the installer has retained/copied the needed paths.
    pub fn mark_recovery_resolved(&mut self) {
        self.recovery_required = false;
        self.recovery_paths.clear();
        self.previous_dir = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TaskValidationError {
    #[error("task ID is empty")]
    EmptyId,
    #[error("App ID must be greater than zero")]
    InvalidAppId,
    #[error("task name and installation directory are required")]
    MissingInstallDetails,
    #[error("installation or staging path is unsafe")]
    InvalidPath,
    #[error("staging and previous paths must not overlap the installation path")]
    InvalidStagingPath,
}

pub fn is_valid_app_id(app_id: u32) -> bool {
    app_id > 0 && app_id != u32::from(u16::MAX) && app_id != u32::from(u16::MAX) + 1
}

fn validate_task_path(path: &Path) -> Result<(), TaskValidationError> {
    if path.as_os_str().is_empty() || !path.is_absolute() || path.components().count() < 2 {
        return Err(TaskValidationError::InvalidPath);
    }
    if path.to_string_lossy().contains('\0') {
        return Err(TaskValidationError::InvalidPath);
    }
    let mut has_normal_component = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(_)
                | std::path::Prefix::VerbatimDisk(_)
                | std::path::Prefix::UNC(_, _)
                | std::path::Prefix::VerbatimUNC(_, _) => {}
                std::path::Prefix::Verbatim(_) | std::path::Prefix::DeviceNS(_) => {
                    return Err(TaskValidationError::InvalidPath);
                }
            },
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => return Err(TaskValidationError::InvalidPath),
            Component::Normal(part) => {
                has_normal_component = true;
                let part = part.to_string_lossy();
                let trimmed = part.trim_end_matches([' ', '.']);
                let device = trimmed.split('.').next().unwrap_or("");
                if trimmed.is_empty()
                    || part.contains(':')
                    || device.eq_ignore_ascii_case("con")
                    || device.eq_ignore_ascii_case("prn")
                    || device.eq_ignore_ascii_case("aux")
                    || device.eq_ignore_ascii_case("nul")
                    || ["COM", "LPT"].iter().any(|prefix| {
                        device.len() == 4
                            && device[..3].eq_ignore_ascii_case(prefix)
                            && device.as_bytes()[3].is_ascii_digit()
                    })
                    || part.contains(['*', '?', '"', '<', '>', '|'])
                {
                    return Err(TaskValidationError::InvalidPath);
                }
            }
        }
    }
    if !has_normal_component {
        return Err(TaskValidationError::InvalidPath);
    }
    Ok(())
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    let left = normalized_path_components(left);
    let right = normalized_path_components(right);
    left.starts_with(&right) || right.starts_with(&left)
}

fn normalized_path_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct QueueSnapshot {
    pub schema_version: u32,
    pub queue_paused: bool,
    pub next_sequence: u64,
    pub tasks: Vec<Task>,
    pub interrupted_ids: Vec<String>,
}

impl QueueSnapshot {
    pub fn validate(&self) -> Result<(), QueueError> {
        if self.schema_version != 1 {
            return Err(QueueError::UnsupportedSchema(self.schema_version));
        }
        let mut ids = BTreeMap::new();
        let mut active = Vec::new();
        let mut duplicate_apps = Vec::new();
        for task in &self.tasks {
            task.validate()?;
            if ids.insert(task.id.as_str(), ()).is_some() {
                return Err(QueueError::DuplicateTaskId(task.id.clone()));
            }
            if task.status.is_active() || task.status == TaskStatus::Queued {
                duplicate_apps.push(task.app_id);
            }
            if task.status.is_active() {
                active.push(task.app_id);
            }
        }
        if active.len() > 1 {
            return Err(QueueError::MultipleActiveTasks);
        }
        duplicate_apps.sort_unstable();
        if duplicate_apps.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(QueueError::DuplicateAppId);
        }
        Ok(())
    }

    pub fn find(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == id)
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|task| task.id == id)
    }
}

#[derive(Debug, Clone)]
pub struct TaskQueue {
    snapshot: QueueSnapshot,
    path: Option<PathBuf>,
    last_progress_persist: BTreeMap<String, u64>,
}

impl Default for TaskQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskQueue {
    pub fn new() -> Self {
        Self {
            snapshot: QueueSnapshot {
                schema_version: 1,
                queue_paused: false,
                next_sequence: 1,
                tasks: Vec::new(),
                interrupted_ids: Vec::new(),
            },
            path: None,
            last_progress_persist: BTreeMap::new(),
        }
    }

    pub fn with_path(path: PathBuf) -> Self {
        let mut queue = Self::new();
        queue.path = Some(path);
        queue
    }

    pub fn load(path: &Path) -> Result<Self, QueueError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::with_path(path.to_path_buf()));
            }
            Err(error) => return Err(QueueError::Io(error)),
        };
        let mut snapshot =
            serde_json::from_slice::<QueueSnapshot>(&bytes).map_err(QueueError::Json)?;
        snapshot.validate()?;
        let mut interrupted_ids = snapshot.interrupted_ids.clone();
        for task in &mut snapshot.tasks {
            let recovered = task.status.recover_on_startup();
            if recovered != task.status {
                task.status = recovered;
                task.error = Some("application exited before the task finished".into());
                task.finished_at = Some(now_seconds());
                task.recovery_required = true;
                task.progress.phase = "interrupted".into();
                if !interrupted_ids.iter().any(|id| id == &task.id) {
                    interrupted_ids.push(task.id.clone());
                }
            }
        }
        snapshot.interrupted_ids = interrupted_ids;
        Ok(Self {
            snapshot,
            path: Some(path.to_path_buf()),
            last_progress_persist: BTreeMap::new(),
        })
    }

    /// Quarantine only explicitly corrupt queue content. I/O failures and
    /// future schemas retain the source and are returned to the caller.
    pub fn load_or_quarantine(path: &Path) -> Result<(Self, Option<PathBuf>), QueueError> {
        match Self::load(path) {
            Ok(queue) => Ok((queue, None)),
            Err(error @ (QueueError::Json(_) | QueueError::Validation(_))) => {
                let _ = error;
                let bytes = fs::read(path).map_err(QueueError::Io)?;
                let backup = quarantine_file(path, &bytes)?;
                fs::remove_file(path).map_err(QueueError::Io)?;
                Ok((Self::with_path(path.to_path_buf()), Some(backup)))
            }
            Err(error) => Err(error),
        }
    }

    pub fn load_from_paths(paths: &DataPaths) -> Result<Self, QueueError> {
        Self::load(&paths.tasks_file())
    }

    pub fn snapshot(&self) -> &QueueSnapshot {
        &self.snapshot
    }

    pub fn tasks(&self) -> &[Task] {
        &self.snapshot.tasks
    }

    pub fn queue_paused(&self) -> bool {
        self.snapshot.queue_paused
    }

    pub fn active_task(&self) -> Option<&Task> {
        self.snapshot
            .tasks
            .iter()
            .find(|task| task.status.is_active())
    }

    pub fn next_queued(&self) -> Option<&Task> {
        self.snapshot
            .tasks
            .iter()
            .find(|task| task.status == TaskStatus::Queued)
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<(), QueueError> {
        let before = self.snapshot.clone();
        self.snapshot.queue_paused = paused;
        self.persist_or_rollback(|this| this.snapshot = before)
    }

    /// Persist the current state after backend-driven events.
    pub fn persist(&self) -> Result<(), QueueError> {
        self.snapshot.validate()?;
        let path = self.path.as_ref().ok_or(QueueError::NoPersistencePath)?;
        let bytes = serde_json::to_vec_pretty(&self.snapshot).map_err(QueueError::Json)?;
        atomic_write(path, &bytes).map_err(QueueError::Io)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), QueueError> {
        self.snapshot.validate()?;
        let bytes = serde_json::to_vec_pretty(&self.snapshot).map_err(QueueError::Json)?;
        atomic_write(path, &bytes).map_err(QueueError::Io)
    }

    pub fn enqueue(&mut self, mut task: Task) -> Result<String, QueueError> {
        task.validate()?;
        if self.has_unfinished_app(task.app_id) {
            return Err(QueueError::DuplicateAppId);
        }
        if self
            .snapshot
            .tasks
            .iter()
            .any(|existing| existing.id == task.id)
        {
            return Err(QueueError::DuplicateTaskId(task.id));
        }
        let id = task.id.clone();
        let before_sequence = self.snapshot.next_sequence;
        task.status = TaskStatus::Queued;
        self.snapshot.tasks.push(task);
        self.snapshot.next_sequence = self.snapshot.next_sequence.saturating_add(1);
        self.persist_or_rollback(|this| {
            this.snapshot.tasks.pop();
            this.snapshot.next_sequence = before_sequence;
        })?;
        Ok(id)
    }

    /// Returns an owned task because starting it mutates queue state.
    pub fn start_next(&mut self, now: u64) -> Result<Option<Task>, QueueError> {
        if self.snapshot.queue_paused || self.active_task().is_some() {
            return Ok(None);
        }
        let Some(index) = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.status == TaskStatus::Queued)
        else {
            return Ok(None);
        };
        let before = self.snapshot.clone();
        if let Err(error) = self.snapshot.tasks[index].transition(TaskStatus::Preparing, now) {
            return Err(QueueError::Transition(error));
        }
        if let Err(error) = self.persist() {
            self.snapshot = before;
            return Err(error);
        }
        Ok(Some(self.snapshot.tasks[index].clone()))
    }

    pub fn transition(&mut self, id: &str, next: TaskStatus, now: u64) -> Result<(), QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        let before = self.snapshot.clone();
        if let Err(error) = self.snapshot.tasks[index].transition(next, now) {
            return Err(QueueError::Transition(error));
        }
        if let Err(error) = self.persist() {
            self.snapshot = before;
            return Err(error);
        }
        Ok(())
    }

    pub fn fail(
        &mut self,
        id: &str,
        message: impl Into<String>,
        now: u64,
    ) -> Result<(), QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        let before = self.snapshot.clone();
        if let Err(error) = self.snapshot.tasks[index].fail(message, now) {
            return Err(QueueError::Transition(error));
        }
        self.persist_or_rollback(|this| this.snapshot = before)
    }

    pub fn stop(&mut self, id: &str, now: u64) -> Result<(), QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        let before = self.snapshot.clone();
        if let Err(error) = self.snapshot.tasks[index].stop(now) {
            return Err(QueueError::Transition(error));
        }
        self.persist_or_rollback(|this| this.snapshot = before)
    }

    /// Only queued tasks can be removed through the legacy entry point.
    pub fn remove_queued(&mut self, id: &str) -> Result<Task, QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        if self.snapshot.tasks[index].status != TaskStatus::Queued {
            return Err(QueueError::OnlyQueuedTasksCanBeRemoved(id.to_string()));
        }
        let before = self.snapshot.clone();
        let removed = self.snapshot.tasks.remove(index);
        self.persist_or_rollback(|this| this.snapshot = before)?;
        Ok(removed)
    }

    /// Remove a queued or finished task record. Active work is never removed:
    /// stopping it first keeps the queue consistent with the running process.
    /// Directory cleanup belongs to the installer and is intentionally not
    /// performed by this data model.
    pub fn remove_task(&mut self, id: &str) -> Result<Task, QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        if self.snapshot.tasks[index].status.is_active() {
            return Err(QueueError::ActiveTaskCannotBeRemoved(id.to_string()));
        }
        if self.snapshot.tasks[index].recovery_required
            || self
                .snapshot
                .interrupted_ids
                .iter()
                .any(|task_id| task_id == id)
        {
            return Err(QueueError::RecoveryRequired(id.to_string()));
        }
        let before = self.snapshot.clone();
        let removed = self.snapshot.tasks.remove(index);
        self.persist_or_rollback(|this| this.snapshot = before)?;
        Ok(removed)
    }

    pub fn retry_terminal(&mut self, id: &str) -> Result<(), QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        if !self.snapshot.tasks[index].status.is_terminal()
            || self.snapshot.tasks[index].status == TaskStatus::Completed
        {
            return Err(QueueError::TaskNotRetryable(id.to_string()));
        }
        if self.snapshot.tasks[index].recovery_required
            || self
                .snapshot
                .interrupted_ids
                .iter()
                .any(|task_id| task_id == id)
        {
            return Err(QueueError::RecoveryRequired(id.to_string()));
        }
        if self.has_unfinished_app(self.snapshot.tasks[index].app_id) {
            return Err(QueueError::DuplicateAppId);
        }
        let before = self.snapshot.clone();
        let task = &mut self.snapshot.tasks[index];
        task.status = TaskStatus::Queued;
        task.error = None;
        task.finished_at = None;
        task.progress = TaskProgress::default();
        task.recovery_required = false;
        self.snapshot
            .interrupted_ids
            .retain(|task_id| task_id != id);
        self.persist_or_rollback(|this| this.snapshot = before)
    }

    /// Store a progress snapshot for an active task. The caller owns
    /// `last_progress_at` (the backend stamps it from the same clock it reports
    /// against); the queue never rewrites the supplied values, so what is shown
    /// to the operator is exactly what the backend reported.
    ///
    /// SteamCMD emits one progress line per chunk, so the in-memory value always
    /// advances but the file is only rewritten when the operator could notice a
    /// difference: a changed percentage, or a first/last sample. Without this the
    /// queue wrote and fsynced the whole `tasks.json` for every single line.
    pub fn update_progress(
        &mut self,
        id: &str,
        progress: TaskProgress,
        now: u64,
    ) -> Result<(), QueueError> {
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        if !self.snapshot.tasks[index].status.is_active() {
            return Err(QueueError::TaskNotActive(id.to_string()));
        }
        let previous = &self.snapshot.tasks[index].progress;
        let percent_changed = match (previous.percent, progress.percent) {
            (Some(before), Some(after)) => (after - before).abs() >= PROGRESS_PERSIST_STEP,
            (None, Some(_)) | (Some(_), None) => true,
            (None, None) => false,
        };
        let time_due = self
            .last_progress_persist
            .get(id)
            .is_none_or(|last| now.saturating_sub(*last) >= 1);
        if !percent_changed && !time_due {
            self.snapshot.tasks[index].progress = progress;
            return Ok(());
        }
        let before = self.snapshot.clone();
        self.snapshot.tasks[index].progress = progress;
        self.persist_or_rollback(|this| this.snapshot = before)?;
        self.last_progress_persist.insert(id.to_owned(), now);
        Ok(())
    }

    pub fn interrupted_ids(&self) -> &[String] {
        &self.snapshot.interrupted_ids
    }

    /// Clear the recovery gate after the installer has applied an explicit
    /// action and move the task to the status that matches that action.
    pub fn mark_recovery_resolved(&mut self, id: &str, next: TaskStatus) -> Result<(), QueueError> {
        if !matches!(
            next,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Stopped
        ) {
            return Err(QueueError::InvalidRecoveryStatus(next));
        }
        let index = self
            .snapshot
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| QueueError::TaskNotFound(id.to_string()))?;
        let before = self.snapshot.clone();
        self.snapshot.tasks[index].mark_recovery_resolved();
        let task = &mut self.snapshot.tasks[index];
        task.status = next;
        task.finished_at = Some(now_seconds());
        task.progress.phase = match next {
            TaskStatus::Completed => "completed".into(),
            TaskStatus::Failed => "failed".into(),
            TaskStatus::Stopped => "stopped".into(),
            _ => unreachable!("validated as terminal"),
        };
        task.progress.percent = (next == TaskStatus::Completed).then_some(100.0);
        if next == TaskStatus::Completed {
            task.error = None;
        }
        self.snapshot
            .interrupted_ids
            .retain(|task_id| task_id != id);
        self.persist_or_rollback(|this| this.snapshot = before)
    }

    pub fn has_unfinished_app(&self, app_id: u32) -> bool {
        self.snapshot.tasks.iter().any(|task| {
            task.app_id == app_id && (task.status == TaskStatus::Queued || task.status.is_active())
        })
    }

    fn persist_or_rollback<F: FnOnce(&mut Self)>(&mut self, rollback: F) -> Result<(), QueueError> {
        if let Err(error) = self.persist() {
            rollback(self);
            Err(error)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("queue I/O error: {0}")]
    Io(#[source] io::Error),
    #[error("invalid queue JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("no persistence path was configured")]
    NoPersistencePath,
    #[error("unsupported queue schema version {0}")]
    UnsupportedSchema(u32),
    #[error("duplicate task ID {0}")]
    DuplicateTaskId(String),
    #[error("an active or queued task already exists for this App ID")]
    DuplicateAppId,
    #[error("task {0} was not found")]
    TaskNotFound(String),
    #[error("multiple active tasks are not allowed")]
    MultipleActiveTasks,
    #[error("only queued tasks can be removed ({0})")]
    OnlyQueuedTasksCanBeRemoved(String),
    #[error("active task {0} cannot be removed")]
    ActiveTaskCannotBeRemoved(String),
    #[error("task {0} is not retryable")]
    TaskNotRetryable(String),
    #[error("recovery resolution requires completed, failed or stopped, got {0:?}")]
    InvalidRecoveryStatus(TaskStatus),
    #[error("task {0} requires recovery before retry")]
    RecoveryRequired(String),
    #[error("task {0} is not active")]
    TaskNotActive(String),
    #[error("task transition failed: {0}")]
    Transition(#[source] TransitionError),
    #[error("invalid task: {0}")]
    Validation(#[source] TaskValidationError),
}

impl From<TaskValidationError> for QueueError {
    fn from(error: TaskValidationError) -> Self {
        Self::Validation(error)
    }
}

use std::time::{SystemTime, UNIX_EPOCH};

fn quarantine_file(path: &Path, bytes: &[u8]) -> Result<PathBuf, QueueError> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for suffix in 0..1000 {
        let candidate = path.with_file_name(if suffix == 0 {
            format!("{name}.corrupt-{stamp}")
        } else {
            format!("{name}.corrupt-{stamp}-{suffix}")
        });
        match crate::config::write_new(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(QueueError::Io(error)),
        }
    }
    Err(QueueError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique quarantine path",
    )))
}

pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn rfc3339_now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "steamserver-tasks-{}-{}-{n}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn task(id: &str, app_id: u32) -> Task {
        Task::new(
            id,
            app_id,
            format!("Server {app_id}"),
            TaskKind::Install,
            PathBuf::from(format!(r"\\?\D:\servers\{app_id}")),
            10,
        )
    }

    fn queue(path: &Path) -> TaskQueue {
        let queue = TaskQueue::with_path(path.to_path_buf());
        queue.persist().unwrap();
        queue
    }

    #[test]
    fn status_machine_allows_only_documented_happy_path() {
        use TaskStatus::*;
        let mut status = Queued;
        for next in [Preparing, Downloading, Verifying, Finalizing, Completed] {
            assert!(status.can_transition_to(next));
            status = status.transition(next).unwrap();
        }
        assert!(status.is_terminal());
        assert!(Completed.transition(Downloading).is_err());
        assert!(Queued.transition(Completed).is_err());
        assert!(Queued.can_transition_to(Failed));
        assert!(Completed.transition(Completed).is_ok());
    }

    #[test]
    fn every_active_status_can_fail_stop_or_interrupt() {
        for status in [
            TaskStatus::Preparing,
            TaskStatus::Downloading,
            TaskStatus::Verifying,
            TaskStatus::Finalizing,
        ] {
            assert!(status.can_transition_to(TaskStatus::Failed));
            assert!(status.can_transition_to(TaskStatus::Stopped));
            assert!(status.can_transition_to(TaskStatus::Interrupted));
            assert!(
                !status.can_transition_to(TaskStatus::Completed)
                    || status == TaskStatus::Finalizing
            );
        }
    }

    #[test]
    fn queue_runs_one_task_at_a_time_in_fifo_order() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        queue.enqueue(task("b", 2)).unwrap();
        queue.enqueue(task("c", 3)).unwrap();
        assert_eq!(queue.start_next(20).unwrap().unwrap().id, "a");
        assert!(queue.start_next(21).unwrap().is_none());
        queue.transition("a", TaskStatus::Downloading, 22).unwrap();
        queue.transition("a", TaskStatus::Verifying, 23).unwrap();
        queue.transition("a", TaskStatus::Finalizing, 24).unwrap();
        queue.transition("a", TaskStatus::Completed, 25).unwrap();
        assert_eq!(queue.start_next(26).unwrap().unwrap().id, "b");
        assert_eq!(queue.tasks().len(), 3);
    }

    #[test]
    fn pause_blocks_queue_but_not_active_transitions() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        queue.enqueue(task("b", 2)).unwrap();
        queue.start_next(20).unwrap();
        queue.set_paused(true).unwrap();
        assert!(queue.start_next(21).unwrap().is_none());
        queue.transition("a", TaskStatus::Downloading, 22).unwrap();
        assert_eq!(
            queue.snapshot().find("a").unwrap().status,
            TaskStatus::Downloading
        );
        queue.transition("a", TaskStatus::Failed, 23).unwrap();
        assert!(queue.start_next(24).unwrap().is_none());
        queue.set_paused(false).unwrap();
        assert_eq!(queue.start_next(25).unwrap().unwrap().id, "b");
    }

    #[test]
    fn duplicate_app_id_guard_covers_queued_and_active() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 740)).unwrap();
        assert!(matches!(
            queue.enqueue(task("b", 740)),
            Err(QueueError::DuplicateAppId)
        ));
        queue.start_next(20).unwrap();
        assert!(matches!(
            queue.enqueue(task("c", 740)),
            Err(QueueError::DuplicateAppId)
        ));
        queue.fail("a", "network", 30).unwrap();
        queue.enqueue(task("d", 740)).unwrap();
    }

    #[test]
    fn only_queued_tasks_can_be_removed() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        queue.enqueue(task("b", 2)).unwrap();
        queue.start_next(20).unwrap();
        assert!(queue.remove_queued("a").is_err());
        assert!(queue.remove_queued("b").is_ok());
        assert_eq!(queue.tasks().len(), 1);
    }

    #[test]
    fn queued_and_finished_task_records_can_be_removed() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        queue.enqueue(task("b", 2)).unwrap();
        queue.enqueue(task("c", 3)).unwrap();
        queue.start_next(20).unwrap();
        assert!(matches!(
            queue.remove_task("a"),
            Err(QueueError::ActiveTaskCannotBeRemoved(_))
        ));
        queue.fail("a", "network", 21).unwrap();
        queue.remove_task("a").unwrap();
        queue.remove_task("b").unwrap();
        assert_eq!(queue.tasks().len(), 1);
        assert_eq!(queue.tasks()[0].id, "c");
    }

    #[test]
    fn recovery_gated_task_cannot_be_removed() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 740)).unwrap();
        queue.start_next(20).unwrap();
        let mut loaded = TaskQueue::load(&path).unwrap();
        assert!(loaded.snapshot().find("a").unwrap().recovery_required);
        assert!(matches!(
            loaded.remove_task("a"),
            Err(QueueError::RecoveryRequired(_))
        ));
    }

    #[test]
    fn retry_preserves_task_and_clears_failure_state() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        queue.start_next(20).unwrap();
        queue.fail("a", "network", 30).unwrap();
        queue.retry_terminal("a").unwrap();
        let retried = queue.snapshot().find("a").unwrap();
        assert_eq!(retried.status, TaskStatus::Queued);
        assert!(retried.error.is_none());
        assert!(retried.finished_at.is_none());
        assert_eq!(retried.started_at, Some(20));
    }

    #[test]
    fn queue_state_round_trips_with_pause_and_recovery_markers() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 1)).unwrap();
        queue.start_next(20).unwrap();
        queue.transition("a", TaskStatus::Downloading, 21).unwrap();
        queue.set_paused(true).unwrap();
        let loaded = TaskQueue::load(&path).unwrap();
        assert!(loaded.queue_paused());
        assert_eq!(loaded.interrupted_ids(), &["a".to_string()]);
        let interrupted = loaded.snapshot().find("a").unwrap();
        assert_eq!(interrupted.status, TaskStatus::Interrupted);
        assert!(interrupted.recovery_required);
        assert!(interrupted.error.is_some());
    }

    #[test]
    fn recovery_marker_can_be_explicitly_cleared() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 1)).unwrap();
        queue.start_next(20).unwrap();
        let mut loaded = TaskQueue::load(&path).unwrap();
        loaded
            .mark_recovery_resolved("a", TaskStatus::Stopped)
            .unwrap();
        assert!(!loaded.snapshot().find("a").unwrap().recovery_required);
        assert!(loaded.interrupted_ids().is_empty());
    }

    #[test]
    fn recovery_resolution_rejects_interrupted_status() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 740)).unwrap();
        queue.start_next(20).unwrap();
        assert!(matches!(
            queue.mark_recovery_resolved("a", TaskStatus::Interrupted),
            Err(QueueError::InvalidRecoveryStatus(TaskStatus::Interrupted))
        ));
    }

    #[test]
    fn corrupt_queue_is_quarantined() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        fs::write(&path, b"broken").unwrap();
        let (queue, backup) = TaskQueue::load_or_quarantine(&path).unwrap();
        assert!(queue.tasks().is_empty());
        let backup = backup.unwrap();
        assert_eq!(fs::read(backup).unwrap(), b"broken");
        assert!(!path.exists());
    }

    #[test]
    fn malformed_queue_schema_is_rejected() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        fs::write(&path, br#"{"schemaVersion":2,"tasks":[]}"#).unwrap();
        assert!(matches!(
            TaskQueue::load(&path),
            Err(QueueError::UnsupportedSchema(2))
        ));
    }

    #[test]
    fn future_schema_is_never_quarantined_or_overwritten() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let original = br#"{"schemaVersion":2,"tasks":[]}"#;
        fs::write(&path, original).unwrap();
        // A queue written by a newer version is not corrupt: it must survive so
        // an older build cannot destroy the newer build's task history.
        assert!(TaskQueue::load_or_quarantine(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn pause_persistence_failure_rolls_back_memory() {
        let temp = TempDir::new();
        // A directory at the queue path makes every write fail.
        let path = temp.0.join("tasks.json");
        fs::create_dir_all(&path).unwrap();
        let mut queue = TaskQueue::with_path(path);
        assert!(queue.set_paused(true).is_err());
        assert!(!queue.queue_paused());
    }

    #[test]
    fn queue_rejects_multiple_active_tasks_on_disk() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 1)).unwrap();
        queue.enqueue(task("b", 2)).unwrap();
        queue.snapshot.tasks[0].status = TaskStatus::Downloading;
        queue.snapshot.tasks[1].status = TaskStatus::Verifying;
        let error = queue.save_to(&path).unwrap_err();
        assert!(matches!(error, QueueError::MultipleActiveTasks));
    }

    #[test]
    fn failed_pause_persistence_rolls_back_in_memory() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let result = queue.set_paused(true);
        assert!(result.is_err());
        assert!(!queue.queue_paused());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn retry_requires_resolved_recovery() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 740)).unwrap();
        queue.start_next(20).unwrap();
        let path = temp.0.join("tasks.json");
        let mut loaded = TaskQueue::load(&path).unwrap();
        let before = loaded.snapshot().clone();
        assert!(matches!(
            loaded.retry_terminal("a"),
            Err(QueueError::RecoveryRequired(_))
        ));
        assert_eq!(loaded.snapshot(), &before);
        loaded
            .mark_recovery_resolved("a", TaskStatus::Stopped)
            .unwrap();
        loaded.retry_terminal("a").unwrap();
        assert_eq!(
            loaded.snapshot().find("a").unwrap().status,
            TaskStatus::Queued
        );
    }

    #[test]
    fn completed_recovery_closes_the_task_and_keeps_it_retryable_for_future_updates() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 740)).unwrap();
        queue.start_next(20).unwrap();
        queue.transition("a", TaskStatus::Interrupted, 30).unwrap();
        assert!(queue.snapshot().find("a").unwrap().recovery_required);
        queue
            .mark_recovery_resolved("a", TaskStatus::Completed)
            .unwrap();
        let task = queue.snapshot().find("a").unwrap();
        assert_eq!(task.status, TaskStatus::Completed);
        assert!(!task.recovery_required);
        assert_eq!(task.progress.percent, Some(100.0));
        assert!(task.error.is_none());
        assert!(queue.interrupted_ids().is_empty());
    }

    #[test]
    fn future_schema_is_not_quarantined() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let bytes = br#"{"schemaVersion":2,"tasks":[]}"#;
        fs::write(&path, bytes).unwrap();
        assert!(matches!(
            TaskQueue::load_or_quarantine(&path),
            Err(QueueError::UnsupportedSchema(2))
        ));
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn task_paths_accept_ordinary_windows_absolute_paths() {
        let ordinary = Task::with_staging_root(
            "ordinary",
            740,
            "Server",
            TaskKind::Install,
            PathBuf::from(r"D:\servers\740"),
            1,
            PathBuf::from(r"D:\servers\.staging"),
        );
        assert_eq!(ordinary.validate(), Ok(()));
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        assert_eq!(queue.enqueue(ordinary).unwrap(), "ordinary");

        let unc = Task::with_staging_root(
            "unc",
            740,
            "Server",
            TaskKind::Install,
            PathBuf::from(r"\\server\share\servers\740"),
            1,
            PathBuf::from(r"\\server\share\servers\.staging"),
        );
        assert_eq!(unc.validate(), Ok(()));
    }

    #[test]
    fn task_paths_reject_roots_devices_and_staging_overlap() {
        for app_id in [0, u32::from(u16::MAX), u32::from(u16::MAX) + 1] {
            assert_eq!(
                task("bad", app_id).validate(),
                Err(TaskValidationError::InvalidAppId)
            );
        }
        for path in [
            r"D:\",
            r"D:\games\..\escape",
            r"D:\bad<name",
            r"D:\NUL",
            r"\\.\NUL",
        ] {
            let mut invalid = task("bad-path", 740);
            invalid.install_dir = PathBuf::from(path);
            assert_eq!(invalid.validate(), Err(TaskValidationError::InvalidPath));
        }
        let mut overlap = task("overlap", 740);
        overlap.staging_dir = overlap.install_dir.join(".staging");
        assert_eq!(
            overlap.validate(),
            Err(TaskValidationError::InvalidStagingPath)
        );
        let mut cover = task("cover", 740);
        cover.install_dir = PathBuf::from(r"D:\Servers\740");
        cover.staging_dir = PathBuf::from(r"d:\servers");
        assert_eq!(
            cover.validate(),
            Err(TaskValidationError::InvalidStagingPath)
        );
        for path in [
            r"D:\CON.txt",
            r"D:\NUL.archive",
            r"D:\safe",
            r"D:\file:stream",
        ] {
            let mut reserved = task("reserved", 740);
            reserved.install_dir = PathBuf::from(path);
            let result = reserved.validate();
            if path == r"D:\safe" {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(TaskValidationError::InvalidPath));
            }
        }
        let explicit = Task::with_staging_root(
            "explicit",
            740,
            "Server",
            TaskKind::Install,
            PathBuf::from(r"\\?\D:\servers\740"),
            1,
            PathBuf::from(r"\\?\D:\staging"),
        );
        assert_eq!(
            explicit.staging_dir,
            PathBuf::from(r"\\?\D:\staging\740-explicit")
        );
        explicit.validate().unwrap();
    }

    #[test]
    fn failed_persistence_rolls_back_enqueue_in_memory() {
        let mut queue = TaskQueue::new(); // no persistence path
        assert!(matches!(
            queue.enqueue(task("a", 1)),
            Err(QueueError::NoPersistencePath)
        ));
        assert!(queue.tasks().is_empty());
    }

    #[test]
    fn progress_updates_require_active_task() {
        let temp = TempDir::new();
        let mut queue = queue(&temp.0.join("tasks.json"));
        queue.enqueue(task("a", 1)).unwrap();
        assert!(queue
            .update_progress("a", TaskProgress::default(), 10)
            .is_err());
        queue.start_next(20).unwrap();
        let progress = TaskProgress {
            percent: Some(50.0),
            phase: "downloading".into(),
            ..TaskProgress::default()
        };
        queue.update_progress("a", progress.clone(), 21).unwrap();
        assert_eq!(queue.snapshot().find("a").unwrap().progress, progress);
    }

    #[test]
    fn sub_step_progress_advances_memory_without_rewriting_the_file() {
        let temp = TempDir::new();
        let path = temp.0.join("tasks.json");
        let mut queue = queue(&path);
        queue.enqueue(task("a", 1)).unwrap();
        queue.start_next(20).unwrap();
        let sample = |percent: f32, downloaded_bytes: u64| TaskProgress {
            percent: Some(percent),
            phase: "downloading".into(),
            downloaded_bytes: Some(downloaded_bytes),
            total_bytes: Some(10_000),
            speed_bytes_per_second: Some(500),
            ..TaskProgress::default()
        };
        queue.update_progress("a", sample(10.0, 1_000), 21).unwrap();
        let persisted = fs::read_to_string(&path).unwrap();

        // Real SteamCMD lines change bytes every time. Within the same second,
        // sub-step movement stays in memory instead of fsyncing tasks.json.
        queue.update_progress("a", sample(10.1, 2_000), 21).unwrap();
        assert_eq!(
            queue.snapshot().find("a").unwrap().progress,
            sample(10.1, 2_000)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), persisted);

        // One second later the latest in-memory bytes reach disk even when the
        // percentage moved by less than the 0.5-point step.
        queue.update_progress("a", sample(10.2, 3_000), 22).unwrap();
        let after_second = fs::read_to_string(&path).unwrap();
        assert_ne!(after_second, persisted);
        assert_eq!(
            queue.snapshot().find("a").unwrap().progress,
            sample(10.2, 3_000)
        );

        // A visible percentage step is persisted immediately.
        queue.update_progress("a", sample(11.0, 4_000), 22).unwrap();
        assert_ne!(fs::read_to_string(&path).unwrap(), after_second);
        assert_eq!(
            queue.snapshot().find("a").unwrap().progress,
            sample(11.0, 4_000)
        );
    }

    #[test]
    fn secrets_are_not_serialized_in_task_options() {
        let json = serde_json::to_string(&TaskOptions::default()).unwrap();
        assert!(!json.to_ascii_lowercase().contains("password"));
        assert!(!json.to_ascii_lowercase().contains("guard"));
        assert!(!json.to_ascii_lowercase().contains("token"));
    }

    #[test]
    fn persisted_json_has_no_slint_dependency_markers() {
        let json = serde_json::to_string(&task("a", 1)).unwrap();
        assert!(!json.contains("ModelRc"));
        assert!(!json.contains("slint"));
    }
}
