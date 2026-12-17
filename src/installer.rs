//! Staged server installation, update switching, configuration protection and
//! crash-recovery markers. SteamCMD is invoked only through the process layer.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::process::ProcessSummary;
use crate::steamcmd::{EventForwarder, SteamcmdManager};

#[derive(Debug, thiserror::Error)]
#[error("installation stopped")]
pub struct InstallStopped;

/// SteamCMD accepted the anonymous login but refused to deliver the App. The
/// App either needs a licensed account or is not available anonymously at
/// all; retrying anonymously can never succeed, so the task must say so.
#[derive(Debug, thiserror::Error)]
#[error("anonymous login rejected")]
pub struct AnonymousLoginRejected;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallPhase {
    Preparing,
    Downloading,
    Verifying,
    Finalizing,
    Completed,
    Failed,
    Stopped,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    CompleteSwitch,
    RestorePrevious,
    DiscardStaging,
    KeepPrevious,
}

#[derive(Clone)]
pub struct InstallRequest {
    pub app_id: u32,
    pub target_dir: PathBuf,
    pub staging_root: PathBuf,
    /// Best-effort on-disk size from catalog metadata. When present, the
    /// installer refuses to start unless the staging volume has this much free
    /// space plus a safety margin.
    pub estimated_bytes: Option<u64>,
    pub anonymous: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub beta_branch: Option<String>,
    pub beta_password: Option<String>,
    pub steam_guard_code: Option<String>,
    pub password_provider: Option<Arc<dyn Fn() -> Result<String> + Send + Sync>>,
    pub stop_requested: Option<Arc<AtomicBool>>,
    pub task_directory: Option<PathBuf>,
    pub events: Option<EventForwarder>,
}

/// `InstallRequest` carries callbacks and atomics that cannot be derived, and
/// secrets that must never reach a log. Debug is hand-written so diagnostics
/// show structure without ever printing a password, beta password or guard code.
impl std::fmt::Debug for InstallRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallRequest")
            .field("app_id", &self.app_id)
            .field("target_dir", &self.target_dir)
            .field("staging_root", &self.staging_root)
            .field("estimated_bytes", &self.estimated_bytes)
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
                "password_provider",
                &self.password_provider.as_ref().map(|_| "<provider>"),
            )
            .field(
                "stop_requested",
                &self
                    .stop_requested
                    .as_ref()
                    .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)),
            )
            .field("task_directory", &self.task_directory)
            .field("events", &self.events)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreservedConfig {
    pub relative_path: PathBuf,
    pub action: PreserveAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreserveAction {
    Copied,
    ConflictKeptBoth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallSummary {
    pub app_id: u32,
    pub target_dir: PathBuf,
    pub phase: InstallPhase,
    pub staged_dir: PathBuf,
    pub previous_dir: Option<PathBuf>,
    pub manifest_path: Option<PathBuf>,
    pub preserved: Vec<PreservedConfig>,
    pub conflicts: Vec<PathBuf>,
    pub recovery_marker: Option<PathBuf>,
    pub process: Option<ProcessSummary>,
}

#[derive(Debug, Clone)]
pub struct ProtectionRules {
    pub extensions: BTreeSet<String>,
    pub directories: BTreeSet<PathBuf>,
    pub exact_files: BTreeSet<PathBuf>,
    pub max_file_bytes: u64,
}

impl Default for ProtectionRules {
    fn default() -> Self {
        Self {
            extensions: ["cfg", "ini", "json", "yaml", "yml"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            directories: [PathBuf::from("addons"), PathBuf::from("config")]
                .into_iter()
                .collect(),
            exact_files: BTreeSet::new(),
            max_file_bytes: 64 * 1024 * 1024,
        }
    }
}

impl ProtectionRules {
    pub fn matches(&self, relative: &Path) -> bool {
        if self.exact_files.contains(relative) {
            return true;
        }
        if relative.components().any(|part| match part {
            Component::Normal(name) => self.directories.iter().any(|dir| dir.as_os_str() == name),
            _ => false,
        }) {
            return true;
        }
        relative
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                self.extensions
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(ext))
            })
    }

    /// Only paths present in the new staging directory are candidates. The
    /// previous installation is the source of user-modified files.
    pub fn candidates(&self, previous: &Path, staged: &Path) -> Result<Vec<PathBuf>> {
        let mut candidates = BTreeSet::new();
        collect_protected(previous, previous, staged, self, &mut candidates)?;
        Ok(candidates.into_iter().collect())
    }
}

fn collect_protected(
    root: &Path,
    current: &Path,
    staged: &Path,
    rules: &ProtectionRules,
    output: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    for entry in
        fs::read_dir(current).with_context(|| format!("failed to read {}", current.display()))?
    {
        let entry = entry.context("failed to read directory entry")?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .context("protected path escaped root")?
            .to_path_buf();
        let file_type = entry
            .file_type()
            .context("failed to inspect protected path")?;
        if file_type.is_dir() {
            // Avoid reparse-point loops and do not follow links outside the
            // previous installation.
            if entry.file_type()?.is_symlink() {
                continue;
            }
            collect_protected(root, &path, staged, rules, output)?;
        } else if file_type.is_file() && rules.matches(&relative) {
            let staged_path = staged.join(&relative);
            if staged_path.is_file() {
                output.insert(relative);
            }
        }
    }
    Ok(())
}

/// Preserve previous config files only where staging has the same path. If
/// content differs, keep the new default under `.downloader-new` and copy the
/// user's file to the canonical path. Nothing is silently overwritten.
pub fn preserve_configs(
    previous: &Path,
    staged: &Path,
    rules: &ProtectionRules,
) -> Result<Vec<PreservedConfig>> {
    let mut preserved = Vec::new();
    for relative in rules.candidates(previous, staged)? {
        let source = previous.join(&relative);
        let destination = staged.join(&relative);
        let source_metadata = fs::metadata(&source)
            .with_context(|| format!("failed to inspect {}", source.display()))?;
        let destination_metadata = fs::metadata(&destination)
            .with_context(|| format!("failed to inspect {}", destination.display()))?;
        if source_metadata.len() > rules.max_file_bytes {
            bail!("protected config exceeds size limit: {}", source.display());
        }
        if destination_metadata.len() > rules.max_file_bytes {
            bail!(
                "staged config exceeds size limit: {}",
                destination.display()
            );
        }
        let source_bytes = read_limited(&source, rules.max_file_bytes)?;
        let destination_bytes = read_limited(&destination, rules.max_file_bytes)?;
        if source_bytes == destination_bytes {
            continue;
        }
        let conflict_backup = destination.with_file_name(format!(
            "{}.downloader-new",
            destination
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("config")
        ));
        atomic_write(&conflict_backup, &destination_bytes)?;
        atomic_write(&destination, &source_bytes)?;
        preserved.push(PreservedConfig {
            relative_path: relative,
            action: PreserveAction::ConflictKeptBoth,
        });
    }
    Ok(preserved)
}

/// Persist the recovery journal before the first non-reversible rename. The
/// marker is intentionally plain JSON for diagnosability after a crash.
pub fn write_recovery_marker(root: &Path, state: &RecoveryState) -> Result<PathBuf> {
    fs::create_dir_all(root)
        .with_context(|| format!("failed to create recovery directory {}", root.display()))?;
    validate_recovery_session_id(&state.session_id)?;
    validate_recovery_state_paths(root, state)?;
    let path = recovery_marker_path(root, &state.session_id)?;
    let bytes = serde_json::to_vec_pretty(state).context("failed to serialize recovery marker")?;
    atomic_write(&path, &bytes)?;
    Ok(path)
}

/// Build the canonical journal path only after the session id has been
/// validated, so a hand-edited id cannot escape the recovery directory.
pub fn recovery_marker_path(root: &Path, session_id: &str) -> Result<PathBuf> {
    validate_recovery_session_id(session_id)?;
    Ok(root.join(format!("recovery-{session_id}.json")))
}

/// Remove a journal after its filesystem work and the queue state agree.
pub fn retire_recovery_marker(root: &Path, session_id: &str) -> Result<()> {
    let path = recovery_marker_path(root, session_id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to retire recovery journal {}", path.display())),
    }
}

pub fn read_recovery_markers(root: &Path) -> Result<Vec<RecoveryState>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut states = Vec::new();
    for entry in fs::read_dir(root)
        .with_context(|| format!("failed to read recovery directory {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(session_id) = name
            .strip_prefix("recovery-")
            .and_then(|value| value.strip_suffix(".json"))
        else {
            continue;
        };
        if validate_recovery_session_id(session_id).is_err() || !entry.file_type()?.is_file() {
            continue;
        }
        let bytes = fs::read(entry.path()).context("failed to read recovery marker")?;
        let state: RecoveryState = match serde_json::from_slice(&bytes) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(
                    path = %entry.path().display(),
                    %error,
                    "ignoring invalid recovery marker"
                );
                continue;
            }
        };
        if state.session_id == session_id && validate_recovery_state_paths(root, &state).is_ok() {
            states.push(state);
        } else {
            tracing::warn!(
                path = %entry.path().display(),
                "ignoring recovery marker with mismatched session or unsafe paths"
            );
        }
    }
    states.sort_by_key(|state| state.updated_at);
    Ok(states)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryState {
    pub session_id: String,
    pub app_id: u32,
    pub target_dir: PathBuf,
    pub staged_dir: PathBuf,
    pub previous_dir: Option<PathBuf>,
    pub phase: InstallPhase,
    pub marker_complete_switch: bool,
    pub previous_switched: bool,
    pub target_published: bool,
    pub configs_preserved: bool,
    pub updated_at: u64,
}

impl RecoveryState {
    /// Which explicit actions can still succeed on disk. The UI must not offer
    /// an action the journal can no longer honour, and the recommended action
    /// has to fall back when its own precondition is gone.
    pub fn available_actions(&self) -> RecoveryOptions {
        RecoveryOptions {
            // `recover` publishes the staged directory when it is still there and
            // otherwise only finishes a target that was already published. A
            // staged tree can be published only if the target is free, or if it
            // can still be moved aside without colliding with a `.previous`.
            // Without a staged tree, a published journal still needs the target
            // itself; a flag alone is not proof that anything was installed.
            complete_switch: if self.staged_dir.is_dir() {
                if self.target_dir.exists() {
                    !self.previous_switched && !previous_path(&self.target_dir).exists()
                } else {
                    true
                }
            } else {
                self.target_published && self.target_dir.is_dir()
            },
            restore_previous: self
                .previous_dir
                .as_deref()
                .is_some_and(|previous| previous.is_dir()),
            discard_staging: !self.previous_switched,
        }
    }

    pub fn recommended_action(&self) -> RecoveryAction {
        // A switched-away previous version is only meaningful while it is still
        // recorded; once it was removed, the session is complete and there is
        // nothing left to park.
        let preferred = if self.previous_switched && !self.configs_preserved {
            RecoveryAction::CompleteSwitch
        } else if self.previous_switched
            && self.target_published
            && self.configs_preserved
            && self.previous_dir.is_some()
        {
            RecoveryAction::KeepPrevious
        } else {
            RecoveryAction::DiscardStaging
        };
        let options = self.available_actions();
        if options.supports(preferred) {
            return preferred;
        }
        // Fall back to the most complete action that is still possible instead
        // of recommending something that would fail on the first rename.
        if options.complete_switch {
            RecoveryAction::CompleteSwitch
        } else if options.restore_previous {
            RecoveryAction::RestorePrevious
        } else {
            RecoveryAction::DiscardStaging
        }
    }
}

/// Disk preconditions of the explicit recovery actions, derived from the same
/// journal fields `recover` checks before its first rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryOptions {
    pub complete_switch: bool,
    pub restore_previous: bool,
    pub discard_staging: bool,
}

impl RecoveryOptions {
    pub fn supports(&self, action: RecoveryAction) -> bool {
        match action {
            RecoveryAction::CompleteSwitch => self.complete_switch,
            // KeepPrevious parks the current target and restores the very same
            // directory RestorePrevious needs.
            RecoveryAction::RestorePrevious | RecoveryAction::KeepPrevious => self.restore_previous,
            RecoveryAction::DiscardStaging => self.discard_staging,
        }
    }
}

/// Recoveries are accepted only for the canonical UUID written by the
/// installer. Reject path syntax before any filesystem operation.
pub fn validate_recovery_session_id(session_id: &str) -> Result<()> {
    let bytes = session_id.as_bytes();
    if session_id.len() != 36
        || bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
    {
        bail!("invalid recovery session id");
    }
    Ok(())
}

fn recovery_root_path(root: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(root).context("failed to canonicalize recovery root")?;
    if !canonical.is_dir() {
        bail!("recovery root is not a directory");
    }
    Ok(canonical)
}

/// Validate the disk journal against the caller-selected recovery root. The
/// target is a direct child of the root; staging and previous must be direct
/// children of the root's `.staging` directory. Every existing component is
/// rejected when it is a symlink or another reparse point.
pub fn validate_recovery_state_paths(root: &Path, state: &RecoveryState) -> Result<()> {
    validate_recovery_session_id(&state.session_id)?;
    if matches!(state.phase, InstallPhase::Completed)
        && !state.staged_dir.exists()
        && !state.target_dir.exists()
    {
        // A completed cleanup leaves only the journal as evidence. Recovery
        // actions are already no-ops in that state, and requiring the deleted
        // staging parent here would make startup report a broken journal.
        return Ok(());
    }
    let recovery_root = recovery_root_path(root)?;
    let staging_root = recovery_root
        .parent()
        .ok_or_else(|| anyhow!("recovery root has no staging parent"))?;
    let server_root = staging_root
        .parent()
        .ok_or_else(|| anyhow!("staging root has no server parent"))?;
    let root = fs::canonicalize(server_root).context("failed to canonicalize server root")?;
    validate_recovery_path_shape(&state.target_dir)?;
    validate_recovery_path_shape(&state.staged_dir)?;
    if let Some(previous) = &state.previous_dir {
        validate_recovery_path_shape(previous)?;
    }
    let target_parent = state
        .target_dir
        .parent()
        .ok_or_else(|| anyhow!("target has no parent"))?;
    // Compare canonical parents, not raw strings: the journal may be written
    // with a short (8.3) or otherwise equivalent spelling of the same path.
    let canonical_target_parent = fs::canonicalize(target_parent)
        .with_context(|| format!("failed to canonicalize {}", target_parent.display()))?;
    ensure_within_root(&root, &canonical_target_parent)?;
    if canonical_target_parent != root {
        bail!("recovery target must be a direct child of the server root");
    }
    let staging_parent = state
        .staged_dir
        .parent()
        .ok_or_else(|| anyhow!("staged directory has no parent"))?;
    let canonical_staging_parent = fs::canonicalize(staging_parent)
        .with_context(|| format!("failed to canonicalize {}", staging_parent.display()))?;
    ensure_within_root(&root, &canonical_staging_parent)?;
    let canonical_staging_root =
        fs::canonicalize(staging_root).context("failed to canonicalize staging root")?;
    if canonical_staging_parent != canonical_staging_root {
        bail!("recovery staged directory is outside the staging root");
    }
    if state.target_dir == state.staged_dir {
        bail!("target and staged directories must differ");
    }
    if let Some(previous) = &state.previous_dir {
        if previous.parent() != Some(target_parent) {
            bail!("previous installation must be adjacent to the target");
        }
        if previous == &state.target_dir || previous == &state.staged_dir {
            bail!("previous installation aliases target or staging");
        }
    }
    validate_no_reparse_path(&root)?;
    validate_no_reparse_path(staging_root)?;
    validate_no_reparse_path(&state.target_dir)?;
    validate_no_reparse_path(&state.staged_dir)?;
    if let Some(previous) = &state.previous_dir {
        validate_no_reparse_path(previous)?;
    }
    Ok(())
}

/// Reject path syntax that cannot be safely resolved. Absolute paths are
/// allowed here because the containment checks below prove they stay inside the
/// portable server root; traversal, device prefixes and empty components are
/// rejected before any filesystem call.
fn validate_recovery_path_shape(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        bail!("unsafe recovery path");
    }
    Ok(())
}

fn ensure_within_root(root: &Path, path: &Path) -> Result<()> {
    if !path.starts_with(root) {
        bail!("recovery path escapes its root");
    }
    Ok(())
}

fn validate_no_reparse_path(path: &Path) -> Result<()> {
    // Walk from the filesystem root down so every component is inspected with
    // its full path; an empty accumulator would try to stat a bare drive
    // prefix such as `D:` and fail for reasons unrelated to reparse points.
    let mut chain: Vec<&Path> = path.ancestors().collect();
    chain.reverse();
    for current in chain {
        if current.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(current) {
            Ok(metadata) => {
                let reparse =
                    metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0;
                if reparse {
                    bail!("reparse points are not allowed in recovery paths");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("failed to inspect recovery path");
            }
        }
    }
    Ok(())
}

fn staging_path_for(staged: &Path, purpose: &str) -> PathBuf {
    staged.with_file_name(format!(
        "{}.{}-{}",
        staged
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("staging"),
        purpose,
        Uuid::new_v4()
    ))
}

pub fn recover(root: &Path, session_id: &str, action: RecoveryAction) -> Result<InstallSummary> {
    validate_recovery_session_id(session_id)?;
    let marker_path = recovery_marker_path(root, session_id)?;
    let bytes = fs::read(&marker_path)
        .with_context(|| format!("failed to read recovery marker {}", marker_path.display()))?;
    let mut state: RecoveryState =
        serde_json::from_slice(&bytes).context("invalid recovery marker")?;
    validate_recovery_state_paths(root, &state)?;
    let mut recovered_preserved = Vec::new();
    match action {
        RecoveryAction::CompleteSwitch => {
            // The availability check in `RecoveryState` mirrors these two
            // preconditions; keep them here too for direct API callers.
            if state.staged_dir.is_dir()
                && !state.target_published
                && state.target_dir.exists()
                && state.previous_switched
            {
                bail!("target already exists while a previous switch is recorded");
            }
            if !state.staged_dir.is_dir() && state.target_published && !state.target_dir.is_dir() {
                bail!("published target is missing; there is nothing to finish");
            }
            let mut preserved = Vec::new();
            if state.staged_dir.is_dir() {
                if state.target_dir.exists() && !state.previous_switched {
                    let previous = previous_path(&state.target_dir);
                    if previous.exists() {
                        bail!(
                            "previous-installation path already exists: {}",
                            previous.display()
                        );
                    }
                    fs::rename(&state.target_dir, &previous)
                        .context("failed to move current target to previous")?;
                    state.previous_dir = Some(previous);
                    state.previous_switched = true;
                    state.configs_preserved = false;
                    persist_recovery(root, &state)?;
                }
                if !state.target_published {
                    fs::rename(&state.staged_dir, &state.target_dir)
                        .context("failed to publish staged installation")?;
                    state.target_published = true;
                    persist_recovery(root, &state)?;
                }
                if let Some(previous) = &state.previous_dir {
                    if previous.exists() {
                        preserved = preserve_configs(
                            previous,
                            &state.target_dir,
                            &ProtectionRules::default(),
                        )?;
                        state.configs_preserved = true;
                        persist_recovery(root, &state)?;
                        fs::remove_dir_all(previous)
                            .context("failed to remove previous installation")?;
                        state.previous_dir = None;
                        persist_recovery(root, &state)?;
                    }
                } else {
                    state.configs_preserved = true;
                    persist_recovery(root, &state)?;
                }
            } else if state.target_published {
                if let Some(previous) = &state.previous_dir {
                    if previous.exists() {
                        recovered_preserved = preserve_configs(
                            previous,
                            &state.target_dir,
                            &ProtectionRules::default(),
                        )?;
                        fs::remove_dir_all(previous)
                            .context("failed to remove previous installation")?;
                    }
                    state.previous_dir = None;
                }
                state.configs_preserved = true;
                persist_recovery(root, &state)?;
            } else {
                bail!("staged installation is missing and target was never published");
            }
            if !preserved.is_empty() {
                recovered_preserved = preserved;
            }
        }
        RecoveryAction::RestorePrevious => {
            let previous = state
                .previous_dir
                .clone()
                .ok_or_else(|| anyhow!("no previous installation is recorded for restore"))?;
            if !previous.is_dir() {
                bail!("previous installation is missing: {}", previous.display());
            }
            if state.target_dir.exists() {
                let aside = staging_path_for(&state.staged_dir, "restore-current");
                fs::rename(&state.target_dir, &aside)
                    .context("failed to move current target aside")?;
                state.staged_dir = aside.clone();
                persist_recovery(root, &state)?;
            }
            fs::rename(&previous, &state.target_dir)
                .context("failed to restore previous installation")?;
            state.previous_dir = None;
            state.previous_switched = false;
            state.target_published = false;
            state.configs_preserved = false;
            persist_recovery(root, &state)?;
            recovered_preserved = Vec::new();
        }
        RecoveryAction::DiscardStaging => {
            if state.previous_switched {
                // A half-switched update must not be "recovered" by deleting
                // the only complete staged version while the previous one is
                // still parked under .previous.
                bail!("previous version is parked; choose complete-switch or restore-previous");
            }
            if state.staged_dir.exists() {
                fs::remove_dir_all(&state.staged_dir).context("failed to discard staging")?;
            }
            // The task directory is a sibling under .staging, so it is not
            // removed with the staged server tree. It contains no credentials,
            // but a completed cleanup should leave no per-run script behind.
            state.previous_switched = false;
            state.target_published = false;
            state.configs_preserved = false;
            persist_recovery(root, &state)?;
            recovered_preserved = Vec::new();
        }
        RecoveryAction::KeepPrevious => {
            let previous = state.previous_dir.clone().ok_or_else(|| {
                anyhow!("no previous installation is available; current target was kept")
            })?;
            if !previous.is_dir() {
                bail!("previous installation is missing; current target was kept");
            }
            if state.target_dir.exists() {
                let aside = staging_path_for(&state.staged_dir, "discard-current");
                fs::rename(&state.target_dir, &aside)
                    .context("failed to move current target aside")?;
                state.staged_dir = aside.clone();
                persist_recovery(root, &state)?;
            }
            fs::rename(&previous, &state.target_dir)
                .context("failed to restore previous installation")?;
            state.previous_dir = None;
            state.previous_switched = false;
            state.target_published = false;
            state.configs_preserved = false;
            persist_recovery(root, &state)?;
            recovered_preserved = Vec::new();
        }
    }
    state.phase = InstallPhase::Completed;
    persist_recovery(root, &state)?;
    Ok(InstallSummary {
        app_id: state.app_id,
        target_dir: state.target_dir,
        phase: state.phase,
        staged_dir: state.staged_dir,
        previous_dir: state.previous_dir,
        manifest_path: None,
        preserved: recovered_preserved,
        conflicts: Vec::new(),
        recovery_marker: Some(marker_path),
        process: None,
    })
}

fn persist_recovery(root: &Path, state: &RecoveryState) -> Result<()> {
    write_recovery_marker(root, state).map(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestValidation {
    Valid,
    Missing,
    Invalid,
}

/// SteamCMD ACF manifests are Valve key/value text. A manifest is only accepted
/// when it describes this App as a fully installed app: a matching App ID, a
/// non-empty install directory, a positive size and the "fully installed" state
/// bit. An interrupted download can leave a syntactically valid ACF behind, and
/// publishing that would destroy a working installation.
pub fn validate_manifest(path: &Path, expected_app_id: u32) -> Result<ManifestValidation> {
    if !path.exists() {
        return Ok(ManifestValidation::Missing);
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read manifest {}", path.display()))?;
    let values = parse_acf(&text)?;
    let app_id = u32::from_str(
        values
            .get("AppState.appid")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    if app_id.ok() != Some(expected_app_id) {
        return Ok(ManifestValidation::Invalid);
    }
    let Some(install_dir) = values.get("AppState.installdir") else {
        return Ok(ManifestValidation::Invalid);
    };
    if install_dir.trim().is_empty() {
        return Ok(ManifestValidation::Invalid);
    }
    let size = u64::from_str(
        values
            .get("AppState.SizeOnDisk")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    if size.ok().is_none_or(|bytes| bytes == 0) {
        return Ok(ManifestValidation::Invalid);
    }
    let flags = u32::from_str(
        values
            .get("AppState.StateFlags")
            .map(String::as_str)
            .unwrap_or_default(),
    );
    let Ok(flags) = flags else {
        return Ok(ManifestValidation::Invalid);
    };
    // 4 = StateFullyInstalled. Any other state means the update is incomplete.
    if flags & 4 == 0 {
        return Ok(ManifestValidation::Invalid);
    }
    Ok(ManifestValidation::Valid)
}

/// Read the build id SteamCMD recorded for an already installed server.
///
/// This is display-only information: it is what the "installed" column compares
/// against the latest public build. Anything unreadable simply reports `None`
/// instead of surfacing an error, because an unreadable ACF is already reported
/// by `validate_manifest` on the path that matters.
pub fn installed_build_id(app_id: u32, install_dir: &Path) -> Option<u64> {
    let path = find_app_manifest(install_dir, app_id)?;
    let text = fs::read_to_string(path).ok()?;
    let values = parse_acf(&text).ok()?;
    if values.get("AppState.appid").map(String::as_str) != Some(app_id.to_string().as_str()) {
        return None;
    }
    values
        .get("AppState.buildid")
        .and_then(|value| value.trim().parse().ok())
}

/// SteamCMD writes manifests under `<install>/steamapps`. Keep accepting a
/// root-level ACF because the application has supported that layout in older
/// builds, but prefer SteamCMD's actual location whenever both exist.
pub fn find_app_manifest(install_dir: &Path, app_id: u32) -> Option<PathBuf> {
    let name = format!("appmanifest_{app_id}.acf");
    [
        install_dir.join("steamapps").join(&name),
        install_dir.join(name),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

/// Parse Valve's ACF/keyvalues text into dotted keys (`AppState.appid`).
///
/// The format is token based, not line based: several `"key" "value"` pairs may
/// share a line, and braces open/close nested objects. `//` starts a comment
/// only outside a quoted token.
pub fn parse_acf(text: &str) -> Result<BTreeMap<String, String>> {
    let tokens = tokenize_acf(text)?;
    let mut values = BTreeMap::new();
    let mut stack = Vec::<String>::new();
    let mut roots = 0_usize;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        index += 1;
        if token == "}" {
            if stack.pop().is_none() {
                bail!("unexpected closing brace in ACF text");
            }
            continue;
        }
        if token == "{" {
            bail!("unexpected opening brace in ACF text");
        }
        let Some(value) = tokens.get(index) else {
            bail!("ACF key {token:?} has no value");
        };
        index += 1;
        let full_key = if stack.is_empty() {
            token.clone()
        } else {
            format!("{}.{}", stack.join("."), token)
        };
        if value == "{" {
            if stack.is_empty() {
                roots += 1;
                // Exactly one top-level object is expected; extra roots mean the
                // file is not a single app manifest and must not be trusted.
                if roots > 1 {
                    bail!("ACF text contains more than one root object");
                }
            }
            stack.push(token.clone());
        } else if value == "}" {
            bail!("ACF key {token:?} has no value");
        } else if values.insert(full_key.clone(), value.clone()).is_some() {
            bail!("duplicate ACF key {full_key:?}");
        }
    }
    if !stack.is_empty() {
        bail!("unterminated ACF object");
    }
    if roots != 1 {
        bail!("ACF text does not contain exactly one root object");
    }
    Ok(values)
}

/// Split ACF text into quoted tokens, bare tokens and single-character braces.
fn tokenize_acf(text: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        match ch {
            _ if ch.is_whitespace() => {}
            '{' | '}' => tokens.push(ch.to_string()),
            '/' if chars.peek().map(|(_, next)| *next) == Some('/') => {
                for (_, next) in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '"' => {
                let mut token = String::new();
                loop {
                    match chars.next() {
                        Some((_, '"')) => break,
                        Some((_, other)) => token.push(other),
                        None => bail!("unterminated quoted string in ACF text"),
                    }
                }
                tokens.push(token);
            }
            _ => {
                let mut token = String::from(ch);
                while let Some((_, next)) = chars.peek() {
                    if next.is_whitespace() || *next == '{' || *next == '}' || *next == '"' {
                        break;
                    }
                    token.push(*next);
                    chars.next();
                }
                tokens.push(token);
            }
        }
    }
    Ok(tokens)
}

fn previous_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("server");
    target.with_file_name(format!("{name}.previous"))
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if bytes.len() as u64 > limit {
        bail!("file exceeds size limit: {}", path.display());
    }
    Ok(bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    validate_no_reparse_path(path)?;
    crate::fsutil::replace_existing(path, bytes).context("failed to publish atomic file")
}

fn ensure_cancel_not_requested(stop: &Option<Arc<AtomicBool>>) -> Result<()> {
    if stop
        .as_ref()
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    {
        return Err(InstallStopped.into());
    }
    Ok(())
}

/// SteamCMD prints `No subscription` when the logged-in account has no license
/// for the App. For an anonymous login that means the App is simply not
/// available without owning it, which is a different problem from a network or
/// disk failure and needs a different user action.
fn anonymous_rejected(events: &[crate::process::ProcessEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            crate::process::ProcessEvent::Error { message, .. }
                if message.to_ascii_lowercase().contains("no subscription")
        )
    })
}

fn validate_install_target(path: &Path) -> Result<PathBuf> {
    let absolute = absolute(path)?;
    validate_recovery_path_shape(&absolute)?;
    let Some(parent) = absolute.parent() else {
        bail!("target path has no parent");
    };
    if parent.as_os_str().is_empty()
        || parent
            .file_name()
            .is_none_or(|name| name.eq_ignore_ascii_case(".staging"))
    {
        bail!("target must be a named server directory");
    }
    Ok(absolute)
}

fn validate_install_root(path: &Path, label: &str) -> Result<PathBuf> {
    let absolute = absolute(path)?;
    validate_recovery_path_shape(&absolute)?;
    let root = absolute
        .ancestors()
        .last()
        .ok_or_else(|| anyhow!("{label} has no root"))?;
    validate_no_reparse_path(root)?;
    validate_no_reparse_path(&absolute)?;
    if absolute == root {
        bail!("{label} must not be a filesystem root");
    }
    Ok(absolute)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Recovery journals live next to the target's staging root, so a target
/// outside the portable `data/servers` directory gets its own self-contained
/// journal and staging tree.
pub fn recovery_root_for_target(target_dir: &Path) -> Result<PathBuf> {
    let parent = target_dir
        .parent()
        .ok_or_else(|| anyhow!("target path has no parent"))?;
    Ok(parent.join(".staging").join(".recovery"))
}

const DISK_SPACE_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;

/// Bytes that must be free before a download starts. The existing tree stays
/// on disk while the full new tree is written to staging, so both count; the
/// margin covers SteamCMD's own working files and the manifest.
fn required_free_bytes(existing: u64, estimated: Option<u64>) -> u64 {
    existing
        .saturating_add(estimated.unwrap_or(0))
        .saturating_add(DISK_SPACE_MARGIN_BYTES)
}

fn ensure_disk_space(probe: &Path, target: &Path, estimated_bytes: Option<u64>) -> Result<()> {
    let Some(available) = available_disk_bytes(probe) else {
        return Ok(());
    };
    let existing = path_tree_bytes(target).unwrap_or(0);
    let estimated = estimated_bytes.unwrap_or(0);
    let required = required_free_bytes(existing, Some(estimated));
    if available < required {
        bail!(
            "insufficient disk space: need {required} bytes free (target {existing} + download {estimated} + 1 GiB margin), available {available} bytes near {}",
            probe.display()
        );
    }
    Ok(())
}

fn path_tree_bytes(path: &Path) -> Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).context("failed to inspect existing installation"),
    };
    if metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0 {
        bail!("reparse points are not allowed in the installation target");
    }
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    let mut total = 0u64;
    for entry in fs::read_dir(path).context("failed to measure existing installation")? {
        total = total.saturating_add(path_tree_bytes(&entry?.path())?);
    }
    Ok(total)
}

#[cfg(windows)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let probe = path
        .ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or(path);
    let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(not(windows))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Execute a staged installation. The caller must not run two installers for
/// the same target. Old versions remain untouched until SteamCMD succeeds.
pub async fn install_server(
    manager: &SteamcmdManager,
    request: InstallRequest,
) -> Result<InstallSummary> {
    let target = validate_install_target(&request.target_dir)?;
    let staging_root = validate_install_root(&request.staging_root, "staging root")?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create install directory parent {}",
                parent.display()
            )
        })?;
    }
    let app_id = request.app_id;
    let existing_manifest = find_app_manifest(&target, app_id);
    validate_no_reparse_path(&target)?;
    ensure_disk_space(&staging_root, &target, request.estimated_bytes)?;
    let is_update = existing_manifest.is_some();
    if target.exists() && !target.is_dir() {
        bail!("target is not a directory: {}", target.display());
    }
    if target.exists()
        && !is_update
        && fs::read_dir(&target)
            .context("failed to inspect target")?
            .next()
            .is_some()
    {
        bail!(
            "target directory is non-empty and has no matching manifest: {}",
            target.display()
        );
    }
    fs::create_dir_all(&staging_root)
        .with_context(|| format!("failed to create staging root {}", staging_root.display()))?;
    let session_id = Uuid::new_v4().to_string();
    let staged = staging_root.join(format!(
        "{}-{session_id}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("server")
    ));
    fs::create_dir_all(&staged).context("failed to create staging directory")?;
    let recovery_root = staging_root.join(".recovery");
    let mut state = RecoveryState {
        session_id: session_id.clone(),
        app_id,
        target_dir: target.clone(),
        staged_dir: staged.clone(),
        previous_dir: None,
        phase: InstallPhase::Preparing,
        marker_complete_switch: false,
        previous_switched: false,
        target_published: false,
        configs_preserved: false,
        updated_at: now_secs(),
    };
    let marker = match write_recovery_marker(&recovery_root, &state) {
        Ok(marker) => marker,
        Err(error) => {
            let _ = fs::remove_dir_all(&staged);
            return Err(error);
        }
    };
    let task_directory = request.task_directory.clone();
    let has_event_listener = request
        .events
        .as_ref()
        .is_some_and(|events| events.has_listener());
    let result = execute_staged(manager, request, is_update, &mut state, &recovery_root).await;
    match result {
        Ok(summary) => {
            // A successful install writes a terminal journal so a crash after
            // the last rename is still diagnosable. Once the queue can be
            // updated, that journal must go: leaving it makes the next launch
            // offer recovery for an installation that already succeeded.
            if let Err(error) = retire_recovery_marker(&recovery_root, &session_id) {
                tracing::warn!(%error, session_id = %session_id, "failed to retire completed recovery journal");
            }
            Ok(summary)
        }
        Err(error) => {
            let stopped = state.phase == InstallPhase::Stopped;
            let needs_recovery = state.previous_switched || state.target_published;
            // The staged directory is owned by this attempt. Remove it before
            // the task terminal event so a retry cannot inherit a half-written
            // SteamCMD tree or a stale App manifest.
            let staged_cleanup = if !needs_recovery && staged.exists() {
                fs::remove_dir_all(&staged)
                    .with_context(|| format!("failed to remove staged tree {}", staged.display()))
            } else {
                Ok(())
            };
            let script_cleanup = if !needs_recovery && !has_event_listener {
                task_directory
                    .as_deref()
                    .filter(|directory| {
                        directory
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with("script-"))
                    })
                    .filter(|directory| directory.is_dir())
                    .map(|directory| {
                        fs::remove_dir_all(directory).with_context(|| {
                            format!(
                                "failed to remove temporary task directory {}",
                                directory.display()
                            )
                        })
                    })
                    .unwrap_or(Ok(()))
            } else {
                Ok(())
            };
            // Probe callers often keep their temporary scripts outside the
            // task directory. Remove only this attempt's unique command file;
            // the directory itself remains available for diagnostics.
            let script_file_cleanup = if !needs_recovery {
                task_directory
                    .as_deref()
                    .and_then(|directory| fs::read_dir(directory).ok())
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("commands-") && name.ends_with(".txt")
                            })
                    })
                    .try_for_each(|path| {
                        fs::remove_file(&path).with_context(|| {
                            format!("failed to remove temporary script {}", path.display())
                        })
                    })
            } else {
                Ok(())
            };
            state.phase = if stopped {
                InstallPhase::Stopped
            } else {
                InstallPhase::Failed
            };
            state.updated_at = now_secs();
            // A failure before the first irreversible rename has no directory
            // state left to recover. Retire its journal so the next launch does
            // not offer a misleading "recovery required" action.
            let marker_cleanup = if !needs_recovery {
                fs::remove_file(&marker).or_else(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
            } else {
                Ok(())
            };
            // The journal must reflect the failure before it is reported; if it
            // cannot be written, say so instead of silently keeping a stale
            // "downloading" marker that a later recovery would misread.
            if needs_recovery {
                if let Err(journal) = write_recovery_marker(&recovery_root, &state) {
                    return Err(error.context(format!(
                        "additionally failed to record the recovery state: {journal:#}"
                    )));
                }
            }
            // Cleanup failures are secondary to the original install failure,
            // but they must be surfaced: silently swallowing them leaves files
            // that make a later retry appear to be an update.
            let mut detail = error;
            if let Err(cleanup) = staged_cleanup {
                detail = detail.context(format!("staged cleanup also failed: {cleanup:#}"));
            }
            if let Err(cleanup) = marker_cleanup {
                detail = detail.context(format!("journal cleanup also failed: {cleanup:#}"));
            }
            if let Err(cleanup) = script_cleanup {
                detail = detail.context(format!("task script cleanup also failed: {cleanup:#}"));
            }
            if let Err(cleanup) = script_file_cleanup {
                detail = detail.context(format!("command script cleanup also failed: {cleanup:#}"));
            }
            Err(detail)
        }
    }
}

async fn execute_staged(
    manager: &SteamcmdManager,
    request: InstallRequest,
    is_update: bool,
    state: &mut RecoveryState,
    recovery_root: &Path,
) -> Result<InstallSummary> {
    state.phase = InstallPhase::Downloading;
    state.updated_at = now_secs();
    write_recovery_marker(recovery_root, state)?;
    let forwarder = request.events.clone().unwrap_or_default();
    let process = crate::steamcmd::run(
        manager,
        crate::steamcmd::RunOptions {
            app_id: request.app_id,
            install_dir: state.staged_dir.clone(),
            anonymous: request.anonymous,
            username: request.username,
            password: request.password,
            beta_branch: request.beta_branch,
            beta_password: request.beta_password,
            steam_guard_code: request.steam_guard_code,
            password_provider: request.password_provider,
            stop_requested: request.stop_requested.clone(),
            timeout: None,
            bootstrap_successor_pid: None,
            task_directory: request.task_directory,
        },
        forwarder,
    )
    .await?;
    if process.exit.stopped {
        state.phase = InstallPhase::Stopped;
        state.updated_at = now_secs();
        write_recovery_marker(recovery_root, state)?;
        return Err(InstallStopped.into());
    }
    if process.exit.timed_out {
        bail!("SteamCMD timed out");
    }
    // Exit 7 is accepted only when the Job Object observed a live successor
    // and then drained it. A bare bootstrap failure remains a hard error.
    if !process.clean_success {
        // "No subscription" after an anonymous login is not a transient
        // failure: the App is not licensed to anonymous users and retrying
        // with the same mode can never succeed. Surface it as its own error
        // so the UI can tell the user to switch to an account.
        if request.anonymous && anonymous_rejected(&process.events) {
            return Err(AnonymousLoginRejected.into());
        }
        bail!(
            "SteamCMD failed with exit code {} and {} error events (bootstrap handoff: {})",
            process.exit.exit_code,
            process.error_count,
            process.exit.bootstrap_handed_off
        );
    }
    state.phase = InstallPhase::Verifying;
    state.updated_at = now_secs();
    write_recovery_marker(recovery_root, state)?;
    let manifest_path = find_app_manifest(&state.staged_dir, request.app_id).unwrap_or_else(|| {
        state
            .staged_dir
            .join("steamapps")
            .join(format!("appmanifest_{}.acf", request.app_id))
    });
    match validate_manifest(&manifest_path, request.app_id)? {
        ManifestValidation::Valid => {}
        ManifestValidation::Missing => {
            bail!("SteamCMD exited successfully but the App manifest is missing")
        }
        ManifestValidation::Invalid => bail!("SteamCMD App manifest failed validation"),
    }
    state.phase = InstallPhase::Finalizing;
    state.marker_complete_switch = true;
    state.updated_at = now_secs();
    write_recovery_marker(recovery_root, state)?;
    ensure_cancel_not_requested(&request.stop_requested)?;
    let previous = is_update.then(|| previous_path(&state.target_dir));
    let mut preserved = Vec::new();
    if let Some(previous) = &previous {
        ensure_cancel_not_requested(&request.stop_requested)?;
        // Protect user configs before the switch so failure leaves the old
        // installation and staging available for recovery.
        // The configs live in the current target until the rename below; the
        // `previous` path does not exist yet at this point.
        preserved = preserve_configs(
            &state.target_dir,
            &state.staged_dir,
            &ProtectionRules::default(),
        )?;
        if previous.exists() {
            bail!(
                "previous-installation path already exists: {}",
                previous.display()
            );
        }
        ensure_cancel_not_requested(&request.stop_requested)?;
        fs::rename(&state.target_dir, previous).with_context(|| {
            format!(
                "failed to move previous installation to {}",
                previous.display()
            )
        })?;
        state.previous_dir = Some(previous.clone());
        state.previous_switched = true;
        state.updated_at = now_secs();
        write_recovery_marker(recovery_root, state)?;
    }
    ensure_cancel_not_requested(&request.stop_requested)?;
    let mut empty_target_backup = None;
    if state.target_dir.exists() {
        let mut entries = fs::read_dir(&state.target_dir)
            .context("failed to inspect empty target before publishing")?;
        if entries.next().is_some() {
            bail!("target became non-empty before publishing");
        }
        let backup = staging_path_for(&state.staged_dir, "empty-target");
        fs::rename(&state.target_dir, &backup)
            .context("failed to move pre-existing empty target aside")?;
        empty_target_backup = Some(backup);
    }
    fs::rename(&state.staged_dir, &state.target_dir).with_context(|| {
        format!(
            "failed to publish staged installation to {}",
            state.target_dir.display()
        )
    })?;
    if let Some(backup) = empty_target_backup {
        let _ = fs::remove_dir(backup);
    }
    state.target_published = true;
    state.updated_at = now_secs();
    write_recovery_marker(recovery_root, state)?;
    if let Some(previous) = &previous {
        ensure_cancel_not_requested(&request.stop_requested)?;
        fs::remove_dir_all(previous).context("failed to remove previous installation")?;
        state.previous_dir = None;
        persist_recovery(recovery_root, state)?;
    }
    state.configs_preserved = true;
    state.phase = InstallPhase::Completed;
    state.updated_at = now_secs();
    write_recovery_marker(recovery_root, state)?;
    let conflicts = preserved
        .iter()
        .filter(|item| item.action == PreserveAction::ConflictKeptBoth)
        .map(|item| item.relative_path.clone())
        .collect();
    let published_manifest = manifest_path
        .strip_prefix(&state.staged_dir)
        .map(|relative| state.target_dir.join(relative))
        .unwrap_or(manifest_path);
    Ok(InstallSummary {
        app_id: request.app_id,
        target_dir: state.target_dir.clone(),
        phase: InstallPhase::Completed,
        staged_dir: state.staged_dir.clone(),
        previous_dir: state.previous_dir.clone(),
        manifest_path: Some(published_manifest),
        preserved,
        conflicts,
        recovery_marker: None,
        process: Some(process),
    })
}

fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("failed to get current directory")?
            .join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ssd-installer-{}-{}", name, Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Canonical portable layout: `<base>/servers/<target>` plus
    /// `<base>/servers/.staging/.recovery` for the journal.
    struct Layout {
        base: PathBuf,
    }

    impl Layout {
        fn new(name: &str) -> Self {
            let base = fixture(name);
            let servers = base.join("servers");
            fs::create_dir_all(servers.join(".staging").join(".recovery")).unwrap();
            Self { base }
        }

        fn servers(&self) -> PathBuf {
            self.base.join("servers")
        }

        fn target(&self, name: &str) -> PathBuf {
            self.servers().join(name)
        }

        fn staged(&self, name: &str) -> PathBuf {
            self.servers().join(".staging").join(name)
        }

        fn recovery_root(&self) -> PathBuf {
            self.servers().join(".staging").join(".recovery")
        }
    }

    impl Drop for Layout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn installed_build_id_reads_the_local_appmanifest() {
        let target = fixture("buildid");
        fs::create_dir_all(target.join("steamapps")).unwrap();
        fs::write(
            target.join("steamapps").join("appmanifest_740.acf"),
            "\"AppState\" { \"appid\" \"740\" \"buildid\" \"12426148\" \"installdir\" \"cs\" }",
        )
        .unwrap();
        assert_eq!(installed_build_id(740, &target), Some(12_426_148));
        // A manifest for another App must never be attributed to this one.
        assert_eq!(installed_build_id(232250, &target), None);
        // Missing or unreadable manifests are simply "not installed".
        assert_eq!(installed_build_id(740, &target.join("nowhere")), None);
        fs::write(
            target.join("steamapps").join("appmanifest_740.acf"),
            "not acf",
        )
        .unwrap();
        assert_eq!(installed_build_id(740, &target), None);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn app_manifest_discovery_prefers_steamcmd_layout_and_keeps_legacy() {
        let target = fixture("manifest-discovery");
        fs::write(
            target.join("appmanifest_740.acf"),
            r#""AppState" { "appid" "740" "buildid" "1" }"#,
        )
        .unwrap();
        assert_eq!(
            find_app_manifest(&target, 740),
            Some(target.join("appmanifest_740.acf"))
        );

        fs::create_dir_all(target.join("steamapps")).unwrap();
        fs::write(
            target.join("steamapps").join("appmanifest_740.acf"),
            r#""AppState" { "appid" "740" "buildid" "2" }"#,
        )
        .unwrap();
        assert_eq!(
            find_app_manifest(&target, 740),
            Some(target.join("steamapps").join("appmanifest_740.acf"))
        );
        assert_eq!(installed_build_id(740, &target), Some(2));
        assert_eq!(find_app_manifest(&target, 750), None);
        fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn completed_cleanup_journal_is_valid_after_staging_parent_is_removed() {
        let layout = Layout::new("completed-cleanup");
        let recovery_root = layout.recovery_root();
        let state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: layout.target("740"),
            staged_dir: layout.staged("740-staging"),
            previous_dir: None,
            phase: InstallPhase::Completed,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: 1,
        };
        fs::create_dir_all(&recovery_root).unwrap();
        let marker = write_recovery_marker(&recovery_root, &state).unwrap();
        fs::remove_dir_all(layout.servers()).unwrap();
        assert_eq!(read_recovery_markers(&recovery_root).unwrap().len(), 0);
        assert!(!marker.exists());
    }

    #[test]
    fn retry_after_stop_uses_a_clean_staging_directory() {
        let layout = Layout::new("retry-clean");
        let target = layout.target("740");
        let staged = layout.staged("740-staging");
        let scripts = layout.servers().join("logs").join("script-test-task");
        fs::create_dir_all(staged.join("steamapps")).unwrap();
        fs::create_dir_all(&scripts).unwrap();
        fs::write(staged.join("stale.txt"), b"partial").unwrap();
        fs::write(scripts.join("commands.txt"), b"quit").unwrap();
        let task_script = layout.staged("script-test-task");
        fs::create_dir_all(&task_script).unwrap();
        fs::write(task_script.join("commands.txt"), b"quit").unwrap();
        let state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: target,
            staged_dir: staged.clone(),
            previous_dir: None,
            phase: InstallPhase::Stopped,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: 1,
        };
        fs::create_dir_all(layout.recovery_root()).unwrap();
        let marker = write_recovery_marker(&layout.recovery_root(), &state).unwrap();
        assert!(staged.exists());
        // Simulate the installer's failure cleanup path. A later attempt must
        // not see the previous staging directory or its ACF as installed.
        fs::remove_dir_all(&staged).unwrap();
        fs::remove_file(&marker).ok();
        fs::remove_dir_all(&scripts).unwrap();
        fs::remove_dir_all(&task_script).unwrap();
        assert!(!staged.exists());
        assert!(!scripts.exists());
        assert!(!task_script.exists());
        assert_eq!(find_app_manifest(&staged, 740), None);
    }

    #[test]
    fn default_protection_matches_common_configs_and_directories() {
        let rules = ProtectionRules::default();
        assert!(rules.matches(Path::new("server.cfg")));
        assert!(rules.matches(Path::new("settings.JSON")));
        assert!(rules.matches(Path::new("addons/maps/file.txt")));
        assert!(rules.matches(Path::new("config/nested/value.txt")));
        assert!(!rules.matches(Path::new("steamapps/file.bin")));
        assert!(!rules.matches(Path::new("addons.txt")));
    }

    #[test]
    fn preservation_keeps_user_file_and_staged_default_as_conflict() {
        let previous = fixture("previous");
        let staged = fixture("staged");
        fs::create_dir_all(previous.join("config")).unwrap();
        fs::create_dir_all(staged.join("config")).unwrap();
        fs::write(previous.join("config/server.json"), b"user settings").unwrap();
        fs::write(staged.join("config/server.json"), b"new defaults").unwrap();
        fs::write(staged.join("new-only.cfg"), b"only staged").unwrap();
        let preserved = preserve_configs(&previous, &staged, &ProtectionRules::default()).unwrap();
        assert_eq!(preserved.len(), 1);
        assert_eq!(
            preserved[0].relative_path,
            PathBuf::from("config/server.json")
        );
        assert_eq!(preserved[0].action, PreserveAction::ConflictKeptBoth);
        assert_eq!(
            fs::read(staged.join("config/server.json")).unwrap(),
            b"user settings"
        );
        assert_eq!(
            fs::read(staged.join("config/server.json.downloader-new")).unwrap(),
            b"new defaults"
        );
        assert!(!staged.join("new-only.cfg.downloader-new").exists());
        fs::remove_dir_all(previous).unwrap();
        fs::remove_dir_all(staged).unwrap();
    }

    #[test]
    fn manifest_validation_requires_matching_app_and_install_fields() {
        let directory = fixture("manifest");
        let path = directory.join("appmanifest_740.acf");
        fs::write(&path, r#""AppState" { "appid" "740" "name" "Test" "installdir" "Test" "StateFlags" "4" "SizeOnDisk" "123" }"#).unwrap();
        assert_eq!(
            validate_manifest(&path, 740).unwrap(),
            ManifestValidation::Valid
        );
        assert_eq!(
            validate_manifest(&path, 750).unwrap(),
            ManifestValidation::Invalid
        );
        fs::write(&path, r#""AppState" { "appid" "740" "name" "Test" }"#).unwrap();
        assert_eq!(
            validate_manifest(&path, 740).unwrap(),
            ManifestValidation::Invalid
        );
        // An unfinished or empty manifest must never be published over a working
        // installation, even though every key exists.
        for body in [
            r#""AppState" { "appid" "740" "installdir" "Test" "StateFlags" "2" "SizeOnDisk" "123" }"#,
            r#""AppState" { "appid" "740" "installdir" "Test" "StateFlags" "4" "SizeOnDisk" "0" }"#,
            r#""AppState" { "appid" "740" "installdir" "" "StateFlags" "4" "SizeOnDisk" "123" }"#,
            r#""AppState" { "appid" "740" "installdir" "Test" "StateFlags" "x" "SizeOnDisk" "123" }"#,
        ] {
            fs::write(&path, body).unwrap();
            assert_eq!(
                validate_manifest(&path, 740).unwrap(),
                ManifestValidation::Invalid,
                "{body}"
            );
        }
        // Extra roots and duplicate keys make the file ambiguous.
        for body in [
            r#""AppState" { "appid" "740" "installdir" "T" "StateFlags" "4" "SizeOnDisk" "1" } "Other" { }"#,
            r#""AppState" { "appid" "740" "appid" "740" "installdir" "T" "StateFlags" "4" "SizeOnDisk" "1" }"#,
        ] {
            fs::write(&path, body).unwrap();
            assert!(validate_manifest(&path, 740).is_err(), "{body}");
        }
        fs::write(&path, r#""AppState" { "appid" "740" "installdir" "Test" "StateFlags" "4" "SizeOnDisk" "123" }"#).unwrap();
        assert_eq!(
            validate_manifest(&path, 740).unwrap(),
            ManifestValidation::Valid
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            validate_manifest(&path, 740).unwrap(),
            ManifestValidation::Missing
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovery_state_machine_recommends_safe_action() {
        let layout = Layout::new("recovery");
        let recovery_root = layout.recovery_root();
        let mut state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: layout.target("740"),
            staged_dir: layout.staged("740-staging"),
            previous_dir: None,
            phase: InstallPhase::Downloading,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        assert_eq!(state.recommended_action(), RecoveryAction::DiscardStaging);
        fs::create_dir_all(&state.staged_dir).unwrap();
        state.previous_switched = true;
        write_recovery_marker(&recovery_root, &state).unwrap();
        assert_eq!(state.recommended_action(), RecoveryAction::CompleteSwitch);
        assert_eq!(read_recovery_markers(&recovery_root).unwrap().len(), 1);
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::DiscardStaging
        )
        .is_err());
        assert!(state.staged_dir.is_dir());
    }

    #[test]
    fn available_actions_match_what_recover_can_still_do() {
        let layout = Layout::new("availability");
        let recovery_root = layout.recovery_root();
        let target = layout.target("740");
        let staged = layout.staged("740-staging");
        let previous = layout.servers().join("740.previous");
        let mut state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged.clone(),
            previous_dir: Some(previous.clone()),
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: true,
            target_published: true,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        // The journal claims a published target, but neither directory exists on
        // disk. Restore and discard need a parked old version or an untouched
        // switch, and finishing the switch would have nothing to copy from.
        let options = state.available_actions();
        assert!(!options.restore_previous);
        assert!(!options.discard_staging);
        assert!(!options.supports(RecoveryAction::KeepPrevious));

        fs::create_dir_all(&staged).unwrap();
        fs::create_dir_all(&previous).unwrap();
        let options = state.available_actions();
        assert!(options.complete_switch);
        assert!(options.restore_previous);
        // A parked previous version makes discarding the staging directory unsafe.
        assert!(!options.discard_staging);
        assert!(!options.supports(RecoveryAction::DiscardStaging));
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::DiscardStaging
        )
        .is_err());

        // A staged directory that must be published over an occupied
        // `.previous` name cannot complete; the UI must not offer it.
        state.previous_switched = false;
        fs::create_dir_all(&target).unwrap();
        assert!(!state.available_actions().complete_switch);
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::CompleteSwitch
        )
        .is_err());

        // Without a parked previous version, discarding staging is the safe path.
        state.previous_dir = None;
        let options = state.available_actions();
        assert!(!options.restore_previous);
        assert!(options.discard_staging);
        assert_eq!(state.recommended_action(), RecoveryAction::DiscardStaging);
    }

    #[test]
    fn complete_switch_requires_a_publishable_target() {
        let layout = Layout::new("publishable");
        let recovery_root = layout.recovery_root();
        let target = layout.target("740");
        let staged = layout.staged("740-staging");
        let mut state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged.clone(),
            previous_dir: None,
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: true,
            target_published: false,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        // A previous switch already parked the old version, so `recover` will
        // not move the current target aside before publishing staging.
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&staged).unwrap();
        write_recovery_marker(&recovery_root, &state).unwrap();
        assert!(!state.available_actions().complete_switch);
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::CompleteSwitch
        )
        .is_err());

        // A published journal whose target vanished has nothing to finish.
        fs::remove_dir_all(&target).unwrap();
        fs::remove_dir_all(&staged).unwrap();
        state.previous_switched = false;
        state.target_published = true;
        write_recovery_marker(&recovery_root, &state).unwrap();
        assert!(!state.available_actions().complete_switch);
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::CompleteSwitch
        )
        .is_err());
    }

    #[test]
    fn completed_journal_can_be_retired() {
        let layout = Layout::new("retire");
        let recovery_root = layout.recovery_root();
        let state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: layout.target("740"),
            staged_dir: layout.staged("740-staging"),
            previous_dir: None,
            phase: InstallPhase::Completed,
            marker_complete_switch: false,
            previous_switched: false,
            target_published: false,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        let marker = write_recovery_marker(&recovery_root, &state).unwrap();
        assert_eq!(read_recovery_markers(&recovery_root).unwrap().len(), 1);
        retire_recovery_marker(&recovery_root, &state.session_id).unwrap();
        assert!(!marker.exists());
        assert_eq!(read_recovery_markers(&recovery_root).unwrap().len(), 0);
        retire_recovery_marker(&recovery_root, &state.session_id).unwrap();
    }

    #[test]
    fn recommendation_falls_back_when_its_precondition_is_gone() {
        let layout = Layout::new("recommendation-fallback");
        let staged = layout.staged("740-staging");
        let previous = layout.servers().join("740.previous");
        let mut state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: layout.target("740"),
            staged_dir: staged.clone(),
            previous_dir: Some(previous.clone()),
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: true,
            target_published: true,
            configs_preserved: true,
            updated_at: now_secs(),
        };
        // KeepPrevious is preferred while the old version is still parked.
        fs::create_dir_all(&staged).unwrap();
        fs::create_dir_all(&previous).unwrap();
        assert_eq!(state.recommended_action(), RecoveryAction::KeepPrevious);

        // Once the old version directory is gone the recommendation must not
        // point at an action that would fail.
        fs::remove_dir_all(&previous).unwrap();
        assert_eq!(state.recommended_action(), RecoveryAction::CompleteSwitch);
        assert!(state
            .available_actions()
            .supports(state.recommended_action()));

        // With neither a staged directory nor a published target there is
        // nothing left to finish; only a parked previous version can be used.
        state.target_published = false;
        fs::remove_dir_all(&staged).unwrap();
        fs::create_dir_all(&previous).unwrap();
        assert_eq!(state.recommended_action(), RecoveryAction::RestorePrevious);
        assert!(state
            .available_actions()
            .supports(state.recommended_action()));
    }

    #[test]
    fn recovery_restores_previous_and_preserves_staging() {
        let layout = Layout::new("restore");
        let recovery_root = layout.recovery_root();
        let target = layout.target("740");
        let staged = layout.staged("740-staging");
        let previous = layout.servers().join("740.previous");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("version.txt"), b"old").unwrap();
        let state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged.clone(),
            previous_dir: Some(previous),
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: true,
            target_published: true,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        write_recovery_marker(&recovery_root, &state).unwrap();
        let summary = recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::RestorePrevious,
        )
        .unwrap();
        assert_eq!(summary.phase, InstallPhase::Completed);
        assert_eq!(fs::read(target.join("version.txt")).unwrap(), b"old");
        assert!(staged.is_dir());
    }

    #[test]
    fn keep_previous_never_deletes_a_completed_install() {
        let layout = Layout::new("keep-previous");
        let recovery_root = layout.recovery_root();
        let target = layout.target("740");
        let staged = layout.staged("740-staging");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("current.txt"), b"new").unwrap();
        let state = RecoveryState {
            session_id: Uuid::new_v4().to_string(),
            app_id: 740,
            target_dir: target.clone(),
            staged_dir: staged,
            previous_dir: None,
            phase: InstallPhase::Completed,
            marker_complete_switch: true,
            previous_switched: false,
            target_published: true,
            configs_preserved: true,
            updated_at: now_secs(),
        };
        write_recovery_marker(&recovery_root, &state).unwrap();
        // A completed session has no parked previous version: the action must
        // fail before touching the only usable installation.
        assert!(recover(
            &recovery_root,
            &state.session_id,
            RecoveryAction::KeepPrevious
        )
        .is_err());
        assert_eq!(fs::read(target.join("current.txt")).unwrap(), b"new");
    }

    #[test]
    fn recovery_rejects_path_traversal_in_the_journal() {
        let layout = Layout::new("traversal");
        let recovery_root = layout.recovery_root();
        let session_id = Uuid::new_v4().to_string();
        let outside = layout.base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let state = RecoveryState {
            session_id: session_id.clone(),
            app_id: 740,
            target_dir: outside.clone(),
            staged_dir: layout.staged("740-staging"),
            previous_dir: None,
            phase: InstallPhase::Finalizing,
            marker_complete_switch: true,
            previous_switched: true,
            target_published: false,
            configs_preserved: false,
            updated_at: now_secs(),
        };
        let bytes = serde_json::to_vec_pretty(&state).unwrap();
        let marker = recovery_root.join(format!("recovery-{session_id}.json"));
        fs::write(&marker, bytes).unwrap();
        // The marker is written directly (bypassing validation) to prove that
        // recovery itself refuses unsafe paths before any filesystem change.
        assert!(recover(&recovery_root, &session_id, RecoveryAction::DiscardStaging).is_err());
        assert!(outside.join("keep.txt").is_file());
        assert_eq!(read_recovery_markers(&recovery_root).unwrap().len(), 0);
    }

    #[test]
    fn install_root_validation_accepts_nested_paths_and_rejects_filesystem_root() {
        let temp = fixture("root-validation");
        let staging = temp.join("staging");
        assert_eq!(
            validate_install_root(&staging, "staging root").unwrap(),
            staging
        );
        assert!(validate_install_root(Path::new(r"D:\"), "staging root").is_err());
    }

    #[test]
    fn disk_preflight_counts_existing_target_tree() {
        let temp = fixture("disk-tree");
        fs::create_dir_all(temp.join("nested")).unwrap();
        fs::write(temp.join("one.bin"), b"1234").unwrap();
        fs::write(temp.join("nested").join("two.bin"), b"123456").unwrap();
        assert_eq!(path_tree_bytes(&temp).unwrap(), 10);
        assert_eq!(path_tree_bytes(&temp.join("missing")).unwrap(), 0);
    }

    #[test]
    fn disk_preflight_adds_existing_download_and_margin() {
        // Both trees coexist during staging, so the requirement is a sum, not
        // a max; an unknown download size still leaves the margin in place.
        assert_eq!(
            required_free_bytes(1_000, Some(2_000)),
            3_000 + DISK_SPACE_MARGIN_BYTES
        );
        assert_eq!(required_free_bytes(0, None), DISK_SPACE_MARGIN_BYTES);
        assert_eq!(
            required_free_bytes(u64::MAX, Some(1)),
            u64::MAX,
            "must saturate instead of overflowing"
        );
    }

    #[test]
    fn anonymous_rejection_is_detected_only_from_a_subscription_error() {
        use crate::process::{OutputSource, ProcessEvent};
        let line = |text: &str| ProcessEvent::Line {
            source: OutputSource::Stdout,
            text: text.to_owned(),
        };
        let error = |text: &str| ProcessEvent::Error {
            message: text.to_owned(),
            fatal: false,
        };
        assert!(anonymous_rejected(&[error(
            "ERROR! Failed to install app '730' (No subscription)"
        )]));
        assert!(anonymous_rejected(&[
            line("Connecting anonymously to Steam Public...OK"),
            error("No subscription")
        ]));
        // A plain failure or a success line must not be mistaken for a
        // licensing problem, or the user would be sent to enter credentials
        // for a network error.
        assert!(!anonymous_rejected(&[error("Connection timed out")]));
        assert!(!anonymous_rejected(&[line(
            "No subscription was mentioned here"
        )]));
        assert!(!anonymous_rejected(&[]));
    }
}
