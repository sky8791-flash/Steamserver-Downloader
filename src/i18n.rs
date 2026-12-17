//! Built-in Simplified Chinese/English strings and external JSON overlays.
//!
//! Missing keys always fall back to Simplified Chinese. Malformed external
//! packs are reported and ignored; they never break application startup.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_LANGUAGE: &str = "zh-CN";
pub const FALLBACK_LANGUAGE: &str = "zh-CN";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Language {
    #[default]
    ZhCn,
    EnUs,
}

impl Language {
    pub fn from_code(code: &str) -> Self {
        let normalized = code.trim().to_ascii_lowercase();
        if normalized == "en" || normalized.starts_with("en-") || normalized.starts_with("en_") {
            Self::EnUs
        } else {
            Self::ZhCn
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::ZhCn => DEFAULT_LANGUAGE,
            Self::EnUs => "en-US",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I18n {
    language: Language,
    external: BTreeMap<String, String>,
    external_source: Option<PathBuf>,
    warnings: Vec<String>,
}

impl Default for I18n {
    fn default() -> Self {
        Self::new(DEFAULT_LANGUAGE)
    }
}

impl I18n {
    pub fn new(code: &str) -> Self {
        Self {
            language: Language::from_code(code),
            external: BTreeMap::new(),
            external_source: None,
            warnings: Vec::new(),
        }
    }

    pub fn language(&self) -> Language {
        self.language
    }

    pub fn set_language(&mut self, code: &str) {
        self.language = Language::from_code(code);
    }

    /// Reload overlays for the selected language. Packs for other languages are
    /// ignored, so multiple installed locales cannot overwrite one another.
    pub fn reload_for_language(&mut self, dir: &Path, code: &str) -> io::Result<()> {
        self.set_language(code);
        self.load_external_dir(dir)
    }

    /// Load JSON packs whose code matches the selected language, in
    /// deterministic file order. A broken pack contributes no partial keys.
    pub fn load_external_dir(&mut self, dir: &Path) -> io::Result<()> {
        self.external.clear();
        self.external_source = None;
        self.warnings.clear();
        if !dir.exists() {
            return Ok(());
        }
        let mut paths = fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let label = path.display().to_string();
            let parsed = match fs::read(&path) {
                Ok(bytes) => {
                    parse_language_pack(&bytes).map_err(|error| format!("{label}: {error}"))
                }
                Err(error) => Err(format!("{label}: {error}")),
            };
            match parsed {
                Ok(pack) if pack_matches_language(&pack.code, self.language.code()) => {
                    self.external.extend(pack.translations);
                    self.external_source = Some(path);
                }
                Ok(pack) => {
                    self.warnings.push(format!(
                        "{label}: skipped pack for language {:?}",
                        pack.code
                    ));
                }
                Err(message) => self.warnings.push(message),
            }
        }
        Ok(())
    }

    /// Merge an in-memory overlay, useful for UI previews and plugins.
    pub fn extend(&mut self, translations: BTreeMap<String, String>) {
        self.external.extend(translations);
    }

    pub fn clear_external(&mut self) {
        self.external.clear();
        self.external_source = None;
        self.warnings.clear();
    }

    pub fn external_source(&self) -> Option<&Path> {
        self.external_source.as_deref()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// UI text resolver: external overlay -> selected built-in -> Chinese.
    /// The returned text borrows either the overlay (this value) or `key`.
    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        if let Some(value) = self.external.get(key) {
            return value;
        }
        builtin(self.language, key).unwrap_or_else(|| builtin(Language::ZhCn, key).unwrap_or(key))
    }

    pub fn has_external(&self, key: &str) -> bool {
        self.external.contains_key(key)
    }

    /// Substitute `{name}` placeholders; unknown placeholders are preserved.
    pub fn format(&self, key: &str, args: &[(&str, &str)]) -> String {
        let template = self.t(key);
        let mut result = template.to_string();
        for (name, value) in args {
            result = result.replace(&format!("{{{name}}}"), value);
        }
        result
    }

    pub fn error(&self, error: &str) -> String {
        let key = format!("error.{error}");
        if self.t(&key) != key {
            return self.t(&key).to_string();
        }
        self.t("error.unknown").to_string()
    }

    pub fn task_status(&self, status: crate::tasks::TaskStatus) -> &str {
        use crate::tasks::TaskStatus;
        match status {
            TaskStatus::Queued => self.t("status.queued"),
            TaskStatus::Preparing => self.t("status.preparing"),
            TaskStatus::Downloading => self.t("status.downloading"),
            TaskStatus::Verifying => self.t("status.verifying"),
            TaskStatus::Finalizing => self.t("status.finalizing"),
            TaskStatus::Completed => self.t("status.completed"),
            TaskStatus::Failed => self.t("status.failed"),
            TaskStatus::Stopped => self.t("status.stopped"),
            TaskStatus::Interrupted => self.t("status.interrupted"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguagePack {
    pub name: String,
    pub code: String,
    #[serde(default)]
    pub translations: BTreeMap<String, String>,
}

fn pack_matches_language(pack_code: &str, selected_code: &str) -> bool {
    let normalize = |code: &str| {
        code.trim()
            .to_ascii_lowercase()
            .replace('_', "-")
            .split('-')
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    normalize(pack_code) == normalize(selected_code)
}

pub fn parse_language_pack(bytes: &[u8]) -> Result<LanguagePack, LanguagePackError> {
    let value: Value = serde_json::from_slice(bytes).map_err(LanguagePackError::Json)?;
    let object = value.as_object().ok_or(LanguagePackError::NotAnObject)?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or(LanguagePackError::MissingName)?
        .trim()
        .to_string();
    let code = object
        .get("code")
        .and_then(Value::as_str)
        .ok_or(LanguagePackError::MissingCode)?
        .trim()
        .to_string();
    if name.is_empty() || code.is_empty() {
        return Err(LanguagePackError::EmptyMetadata);
    }
    let translations = object
        .get("translations")
        .and_then(Value::as_object)
        .ok_or(LanguagePackError::MissingTranslations)?
        .iter()
        .filter_map(|(key, value)| {
            value
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .map(|text| (key.clone(), text.to_string()))
        })
        .collect();
    Ok(LanguagePack {
        name,
        code,
        translations,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum LanguagePackError {
    #[error("invalid language pack JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("language pack root must be an object")]
    NotAnObject,
    #[error("language pack is missing a non-empty name")]
    MissingName,
    #[error("language pack is missing a non-empty code")]
    MissingCode,
    #[error("language pack translations must be an object")]
    MissingTranslations,
    #[error("language pack name and code must not be empty")]
    EmptyMetadata,
}

// Include keys not present in either language. The canonical list is kept in
// this module so adding a UI string does not require touching Cargo/build files.
fn builtin(language: Language, key: &str) -> Option<&'static str> {
    if language == Language::ZhCn {
        return chinese(key);
    }
    let english = match key {
        "app.name" => "Steamserver-Downloader",
        "nav.download" => "Download",
        "nav.tasks" => "Tasks",
        "nav.settings" => "Settings",
        "nav.download_page" => "Download servers",
        "nav.tasks_page" => "Task queue",
        "nav.settings_page" => "Settings",
        "page.download_subtitle" => "Choose from the catalog or enter an App ID",
        "page.tasks_subtitle" => "One task runs at a time; the rest wait in order",
        "page.settings_subtitle" => "SteamCMD, credentials, appearance and updates",
        "shell.portable" => "Portable mode · data/",
        "action.start_download" => "Start download",
        "action.stop_task" => "Stop task",
        "action.open_folder" => "Open folder",
        "action.view_logs" => "View logs",
        "action.logs" => "Logs",
        "action.log_folder" => "Log folder",
        "action.retry" => "Retry",
        "action.remove" => "Remove",
        "action.save" => "Save",
        "action.cancel" => "Cancel",
        "action.browse" => "Browse",
        "action.back" => "Back",
        "action.next" => "Continue",
        "action.start_using" => "Start",
        "action.diagnostics" => "Diagnostics",
        "action.ok" => "OK",
        "action.exit" => "Exit",
        "action.refresh_versions" => "Refresh versions",
        "action.clear_catalog_cache" => "Clear metadata cache",
        "action.test_proxy" => "Test proxy",
        "action.testing_proxy" => "Testing…",
        "action.open_location" => "Open location",
        "action.auto_download" => "Download / update",
        "action.complete_switch" => "Apply new version",
        "action.restore_previous" => "Roll back update",
        "action.discard_staging" => "Discard staging",
        "action.handle_recovery" => "Handle…",
        "action.hide_window" => "Hide window",
        "action.quit_app" => "Quit application",
        "exit.title" => "Close application",
        "exit.body" => "Choose whether to quit the application completely or hide the window and keep running tasks in the background.",
        "action.pause_queue" => "Pause queue",
        "action.resume_queue" => "Resume queue",
        "action.add_custom" => "Save custom entry",
        "catalog.featured" => "Featured",
        "catalog.custom" => "Custom",
        "catalog.all" => "All entries",
        "catalog.search_placeholder" => "Search games or App ID…",
        "catalog.filter_all" => "All",
        "catalog.filter_featured" => "Featured",
        "catalog.filter_favorites" => "Favorites",
        "catalog.favorite_add" => "Add to favorites",
        "catalog.favorite_remove" => "Remove from favorites",
        "catalog.manual_app_id" => "Manual App ID",
        "catalog.app_id_example" => "For example, 740",
        "catalog.install_dir_placeholder" => "Installation directory (press Enter to apply)",
        "catalog.account_scope" => "Steam account (password and Guard are used only for this task)",
        "catalog.username_placeholder" => "Steam username",
        "catalog.password_placeholder" => "Password",
        "catalog.guard_placeholder" => "Steam Guard code",
        "catalog.advanced_closed" => "Advanced options  +",
        "catalog.advanced_open" => "Advanced options  −",
        "catalog.beta_branch_placeholder" => "Beta branch (public by default)",
        "catalog.beta_password_placeholder" => "Beta password (optional)",
        "catalog.offline" => "Offline snapshot",
        "catalog.cache_stale" => "Showing cached metadata",
        "catalog.empty" => "No matching servers",
        "settings.catalog_sources" => "Catalog sources",
        "settings.catalog_sources_hint" => "Add manifest URLs maintained by the community to extend the server list.",
        "settings.catalog_sources_auto" => "Check enabled catalog sources at startup",
        "catalog.source.empty" => "No catalog sources yet. Add a manifest URL to pull servers from a community-maintained repository.",
        "catalog.source.add" => "Add source",
        "catalog.source.refresh" => "Refresh",
        "catalog.source.refresh_all" => "Refresh all",
        "catalog.source.enable" => "Enable",
        "catalog.source.disable" => "Disable",
        "catalog.source.remove" => "Remove",
        "catalog.source.name_placeholder" => "Name (optional)",
        "catalog.source.url_placeholder" => "Manifest URL (https://…)",
        "catalog.source.add_title" => "Add catalog source",
        "catalog.source.notice_title" => "Third-party catalog source",
        "catalog.source.notice_body" => "Catalog source content is maintained by third parties and is not verified by this app. It is metadata only; actual downloads are still governed by SteamCMD.",
        "catalog.source.notice_confirm" => "I understand",
        "catalog.source.never_refreshed" => "Never refreshed",
        "catalog.source.last_refresh" => "Last refreshed: {time}",
        "catalog.source.status_disabled" => "Disabled",
        "catalog.source.status_error" => "Last refresh failed: {detail}",
        "catalog.source.error.network" => "Network failure: {detail}",
        "catalog.source.error.json" => "Manifest is not valid JSON: {detail}",
        "catalog.source.error.validation" => "Manifest validation failed: {detail}",
        "catalog.source.error.kept" => "{message} The last successful snapshot is still in use.",
        "catalog.source.notice.added" => "Added catalog source \"{name}\"; refreshing…",
        "catalog.source.notice.refreshed" => "Catalog source \"{name}\" updated: {count} entries",
        "catalog.source.notice.unchanged" => "Catalog source \"{name}\" is unchanged",
        "catalog.source.notice.removed" => "Removed catalog source \"{name}\"",
        "catalog.source.notice.enabled" => "Enabled catalog source \"{name}\"",
        "catalog.source.notice.disabled" => "Disabled catalog source \"{name}\"",
        "catalog.source.notice.invalid_url" => "The manifest URL must start with https://",
        "catalog.source.notice.save_failed" => "Could not save the catalog source: {detail}",
        "catalog.source.notice.duplicate_url" => "This manifest URL is already in the list",
        "catalog.source.recommended_name" => "Steamserver community catalog (recommended)",
        "task.app_id" => "App ID",
        "task.install_dir" => "Installation directory",
        "task.login" => "Login",
        "task.anonymous" => "Anonymous",
        "task.account" => "Steam account",
        "task.login_unknown" => "Login mode unconfirmed",
        "task.branch" => "Beta branch",
        "task.advanced" => "Advanced options",
        "task.details" => "Installation details",
        "task.history" => "History",
        "task.no_active" => "No active task",
        "task.waiting" => "Waiting for task",
        "task.queued_count" => "{count} queued",
        "task.progress" => "{downloaded} / {total}",
        "task.speed" => "{speed}/s",
        "task.remaining" => "Time remaining: {time}",
        "task.logs" => "Task log",
        "task.empty_tasks" => "No tasks yet. Choose a server on the Download page, then start it.",
        "task.recovery_required" => "Recovery required",
        "task.recovery_hint_ready" => "Queued and finished tasks can be removed; failed, stopped, or interrupted anonymous tasks can be retried. Account tasks must be created again.",
        "task.recovery_hint_pending" => "{count} unfinished installation(s) need handling: use Handle… on the task row.",
        "recovery.title" => "Installation unfinished",
        "recovery.body" => "The last update stopped while switching directories, so half-finished files are still on disk. Choose how to close it out; the app will not decide for you.",
        "recovery.recommended" => "Recommended",
        "recovery.complete_effect" => "Replace the old version and keep the configs you changed.",
        "recovery.complete_detail" => "The new version becomes the live directory, your changed configs are copied over from the old one, then the old version is deleted. You cannot go back afterwards.",
        "recovery.restore_effect" => "Go back to the pre-update version; new files stay in staging.",
        "recovery.restore_detail" => "The current directory moves aside and the pre-update version is renamed back. You can download the update again later.",
        "recovery.discard_effect" => "Abandon this update and delete only the half-downloaded staging folder.",
        "recovery.discard_detail" => "The staging folder is deleted and the installed version is left untouched.",
        "recovery.unavailable_complete" => "Neither the staged nor the new version is on disk, so the new version cannot be applied.",
        "recovery.unavailable_restore" => "No pre-update version directory is available.",
        "recovery.unavailable_discard" => "The previous version has already been moved aside; apply the new version or roll back the update instead.",
        "recovery.none_available" => "No recovery option is possible on disk any more. Check the task log.",
        "recovery.choose_hint" => "Hover an option to see what it does. Nothing is applied until you pick one.",
        "recovery.confirm_idle" => "Pick an option first",
        "recovery.done_title" => "Recovery complete",
        "recovery.done_complete" => "The new version was applied. The task is marked completed.",
        "recovery.done_restore" => "Rolled back to the pre-update version. Staging files were kept; you can retry later.",
        "recovery.done_discard" => "Staging files were cleaned up. The task record was kept so you can retry or delete it.",
        "recovery.retry_blocked" => "Choose how to close it out under Handle… before retrying this task.",
        "recovery.not_needed" => "This task does not need recovery.",
        "recovery.start_blocked" => "An unfinished installation exists for this directory. Use Handle… before starting a new task.",
        "recovery.retry_blocked_detail" => "An unfinished installation recovery is still recorded for {path}. Resolve it with Handle… before retrying.",
        "task.auto_retry_once" => "Retry once",
        "version.unknown" => "Version unknown",
        "version.latest" => "Latest build {build}",
        "version.latest_at" => "Latest build {build} · {time}",
        "version.latest_unavailable" => "Latest version not fetched yet (use Refresh versions)",
        "version.local_update" => "Local build {build} · update available",
        "version.local_current" => "Local build {build} · up to date",
        "version.local" => "Local build {build}",
        "version.not_installed" => "Not installed locally",
        "catalog.genre_all" => "Any genre",
        "catalog.verified" => "Verified on Windows",
        "catalog.unverified" => "Not verified on Windows — the offline list may be out of date",
        "size.unknown" => "Download size not fetched yet (use Refresh versions)",
        "size.exact" => "Estimated {size} on disk",
        "size.range" => "Estimated {min} to {max} on disk",
        "size.shared_only" => "Estimated {size} on disk (the source does not label it by platform)",
        "size.shared_note" => "includes {shared} of content the source does not label by platform",
        "size.disclaimer" => "An estimate from Steam's public metadata, not a guarantee. SteamCMD decides what is actually written.",
        "settings.language" => "Language",
        "settings.theme" => "Theme",
        "settings.theme.system" => "Follow Windows",
        "settings.theme.light" => "Light",
        "settings.theme.dark" => "Dark",
        "settings.steamcmd" => "SteamCMD",
        "settings.steamcmd_management" => "SteamCMD management",
        "settings.source" => "Source",
        "settings.steamcmd.managed" => "Manage automatically",
        "settings.steamcmd.manual" => "Use existing SteamCMD",
        "settings.servers_root" => "Default server directory",
        "settings.server_directory" => "Server directory",
        "settings.default_root" => "Default installation root",
        "settings.root_placeholder" => "Leave empty for data/servers (press Enter to apply)",
        "settings.network" => "Network",
        "settings.proxy_server" => "Proxy server",
        "settings.proxy_placeholder" => "Leave empty for the system proxy, e.g. http://127.0.0.1:7890",
        "settings.proxy_hint" => "Used for version metadata, SteamCMD downloads and application updates.",
        "settings.proxy_test_success" => "Proxy test succeeded.",
        "settings.proxy_test_failed" => "Proxy test failed",
        "settings.servers_root_selected" => "Server root selected, saving…",
        "settings.picker_failed" => "Could not open the picker; paste the full path instead.",
        "settings.manual_source_invalid" => "Manual mode needs a valid steamcmd.exe path.",
        "settings.root_must_be_absolute" => "The server root must be an absolute path.",
        "settings.account_credentials" => "Account and credentials",
        "settings.save_password" => "Save password with Windows DPAPI",
        "settings.credential_hint" => "Accounts are not saved by default; the encrypted file is bound to the current Windows user.",
        "settings.appearance_language" => "Appearance and language",
        "settings.language.chinese" => "简体中文",
        "settings.language.english" => "English",
        "settings.appearance_hint" => "Theme and language apply immediately and are saved to data/settings.json.",
        "settings.program_update" => "Application updates",
        "update.checking" => "Checking for updates…",
        "update.downloading" => "Downloading update",
        "update.verifying" => "Verifying update…",
        "update.available" => "Update {version} is available (current {current}).",
        "update.up_to_date" => "You are on the latest version ({version}).",
        "update.paused" => "Paused",
        "proxy.test_title" => "Proxy test",
        "settings.manual_path_placeholder" => "Full path to steamcmd.exe (press Enter to apply)",
        "settings.proxy" => "Proxy",
        "settings.updates" => "Updates",
        "settings.auto_update" => "Check for updates automatically",
        "settings.update_channel" => "Update channel",
        "settings.channel.stable" => "Stable",
        "settings.channel.preview" => "Preview",
        "settings.save_username" => "Save username",
        "settings.about" => "About",
        "settings.diagnostics" => "Export diagnostics",
        "settings.manual_path" => "SteamCMD executable",
        "settings.saved" => "Settings saved",
        "settings.save_failed" => "Settings save failed: {detail}",
        "settings.read_only" => "Settings use a newer schema version. The file was left unchanged and settings are read-only in this session.",
        "settings.recovered_warning" => "Settings were damaged and reset to defaults. The damaged file was kept at {path}.",
        "settings.warning_title" => "Settings were not loaded normally",
        "settings.error.manual_path_required" => "Manual mode requires the full path to steamcmd.exe.",
        "settings.error.manual_path_absolute" => "SteamCMD path must be absolute: {path}.",
        "settings.error.manual_path_missing" => "SteamCMD path does not exist or is not a file: {path}.",
        "settings.error.root_absolute" => "Server root must be an absolute path: {path}.",
        "settings.error.proxy_invalid" => "Invalid proxy URL: {detail}.",
        "settings.language_changed" => "Language changed",
        "settings.credentials_cleared" => "Saved credentials cleared",
        "settings.password_clear_hint" => "Leave the password empty to keep the saved password. Use Clear saved credentials to remove it.",
        "action.clear_credentials" => "Clear saved credentials",
        "action.choose_directory" => "Choose…",
        "action.show_window" => "Show window",
        "action.minimize" => "Minimize",
        "action.close" => "Close",
        "action.install_update" => "Download and install update",
        "action.check_updates" => "Check for updates",
        "action.checking_updates" => "Checking…",
        "action.download_update" => "Download update",
        "action.pause_update" => "Pause download",
        "action.resume_update" => "Resume download",
        "action.quit_and_install_update" => "Quit and install update",
        "update.confirm_title" => "Update is ready",
        "update.confirm_body" => "A task is running. Wait to install after it finishes, stop all tasks and update now, or cancel and keep working.",
        "update.wait_task" => "Wait for current task",
        "update.stop_all" => "Stop all and update",
        "update.cancel" => "Cancel",
        "steam.conflict_title" => "Steam is already running",
        "steam.conflict_body" => "SteamCMD may sign this account out of the desktop Steam client. Continue only if being signed out is acceptable.",
        "steam.conflict_continue" => "Continue anyway",
        "steam.conflict_cancel" => "Cancel task",
        "update.result.completed_title" => "Update completed",
        "update.result.completed_body" => "The application was updated to {version}.",
        "update.result.rolled_back_title" => "Update rolled back",
        "update.result.rolled_back_body" => "The update did not pass its health check, so the previous version {version} was restored. Reason: {reason}",
        "update.result.failed_title" => "Update failed",
        "update.result.failed_body" => "The update did not complete. Reason: {reason}",
        "update.result.unknown_reason" => "no reason was recorded",
        "action.show_previous_logs" => "Show previous logs",
        "action.hide_logs" => "Hide log history",
        "task.no_logs" => "(No logs yet)",
        "task.log_history" => "Log history",
        "notice.operation_failed" => "Operation failed",
        "notice.ready" => "Ready",
        "notice.ready_to_choose" => "Choose a server to create a download task.",
        "notice.custom_saved" => "Custom entry saved",
        "notice.custom_deleted" => "Deleted custom entry App {id}",
        "notice.interrupted_tasks" => "{count} interrupted task(s) need recovery",
        "notice.task_removed" => "Task record removed: {name}",
        "notice.pending_recoveries" => "{count} unfinished installation(s) found. Use Handle… on the task page to choose how to close them out.",
        "notice.queue_paused" => "Queue is paused",
        "notice.catalog_cache_cleared" => "Cleared {count} cached metadata entries.",
        "notice.versions_updated" => "Version information updated for {count} server(s).",
        "notice.versions_partial" => "Version information updated for {fetched}; {failed} could not be fetched.",
        "notice.versions_unavailable" => "Version information is temporarily unavailable; previous results were kept.",
        "notice.versions_not_saved" => "Version data was updated in memory but could not be saved: {detail}",
        "notice.favorite_save_failed" => "Could not save favorites: {detail}",
        "notice.choose_server_first" => "Choose a server above before selecting its installation directory.",
        "notice.choose_server_to_edit_dir" => "Choose a server before entering its installation directory.",
        "notice.install_dir_empty" => "Installation directory cannot be empty.",
        "notice.install_dir_saved" => "Installation directory saved: {path}",
        "notice.picker_failed" => "Could not open the picker. Paste the full path instead.",
        "notice.no_server_selected" => "No server is selected.",
        "notice.not_installed_at" => "This server is not installed at {path}.",
        "notice.open_failed_copied" => "Could not open: {error}. The path was copied to the clipboard: {path}",
        "notice.open_failed" => "Could not open: {error}. Path: {path}",
        "notice.log_opened" => "Opened log: {path}",
        "notice.log_dir_opened" => "Opened log directory: {path}",
        "notice.credentials_not_saved" => "(saved credentials were not written: {detail})",
        "notice.queue_quarantined" => "The task queue file was corrupt. It was moved to {path} and a new empty queue was created.",
        "notice.stall_warning" => "No effective progress for 10 minutes. The connection may be interrupted; keep waiting or stop the task.",
        "notice.steam_client_running" => "Steam is running. SteamCMD may sign this account out; keep waiting or stop the task if that is not intended.",
        "notice.settings_warning" => "{message}",
        "notice.latest_release" => "Latest release: {version}",
        "notice.update_ready" => "Update {version} is verified at {path}. It will be applied after exit.",
        "notice.updater_unavailable" => "Update installation is not available in this build",
        "notice.window_restored" => "Window restored from the taskbar",
        "notice.window_hidden" => "Window hidden. Use the tray icon to restore it.",
        "notice.window_minimized" => "Window minimized. Launching the app again restores this instance.",
        "error.invalid_install_dir" => "Enter a non-empty installation directory.",
        "error.install_dir_must_be_absolute" => "Installation directory must be an absolute path: {path}.",
        "error.builtin_catalog_cannot_delete" => "App {id} is a built-in catalog entry and cannot be deleted.",
        "error.account_retry_requires_new_task" => "Account tasks cannot be retried safely because Steam Guard and one-time credentials are not stored. Create a new task and enter the credentials again.",
        "error.anonymous_rejected" => "This server does not allow anonymous download. Switch the login mode to \"Steam account\", enter your credentials and start a new task.",
        "error.command_worker_failed" => "Command worker panicked; restart the application.",
        "dialog.pick_install_dir" => "Choose server installation directory",
        "dialog.pick_servers_root" => "Choose default server directory",
        "dialog.pick_steamcmd" => "Choose steamcmd.exe",
        "first_run.welcome" => "Welcome",
        "first_run.welcome_body" => "Download, update and verify dedicated-server files with SteamCMD. This app never starts a server.",
        "first_run.source" => "Choose a SteamCMD source",
        "first_run.source_body" => "Managed mode downloads from Valve's official address. You can also point to an existing installation.",
        "first_run.directory" => "Choose the default server directory",
        "first_run.directory_body" => "Each App gets its own folder under the selected server root.",
        "first_run.finish" => "Finish",
        "first_run.finish_body" => "You can change the source, directories, proxy and appearance later in Settings.",
        "status.queued" => "Queued",
        "status.preparing" => "Preparing",
        "status.downloading" => "Downloading",
        "status.verifying" => "Verifying",
        "status.finalizing" => "Finalizing",
        "status.completed" => "Completed",
        "status.failed" => "Failed",
        "status.stopped" => "Stopped",
        "status.interrupted" => "Interrupted",
        "status.paused" => "Queue paused",
        "status.connected" => "Connected",
        "status.verified" => "Verified",
        "status.not_checked" => "Updates not checked",
        "error.data_dir_readonly" => {
            "The data directory is not writable: {path}. Choose another data directory."
        }
        "error.settings_corrupt" => "Settings were damaged and reset. A backup was kept.",
        "error.settings_save_failed" => "Settings could not be saved: {detail}",
        "error.catalog_corrupt" => {
            "The catalog was damaged. The built-in offline catalog is being used."
        }
        "error.catalog_save_failed" => "The catalog could not be saved: {detail}",
        "error.invalid_app_id" => "Enter an App ID greater than zero.",
        "error.duplicate_task" => "A running or queued task already exists for this App ID.",
        "error.task_not_found" => "The task no longer exists.",
        "error.only_queued_remove" => "Only queued tasks can be removed.",
        "error.task_not_retryable" => "This task cannot be retried.",
        "error.invalid_transition" => "The task state changed unexpectedly ({from} → {to}).",
        "error.steamcmd_missing" => "SteamCMD was not found. Select steamcmd.exe in Settings.",
        "error.steamcmd_failed" => "SteamCMD exited with code {code}. Review the task log.",
        "error.disk_space" => "Not enough free disk space. At least {required} is required.",
        "error.path_not_empty" => {
            "The installation directory is not empty. Back it up or choose another directory."
        }
        "error.network" => "Network request failed. Existing cached data remains available.",
        "error.timeout" => "The operation timed out. Check the connection and retry.",
        "error.staging_recovery" => {
            "An unfinished installation was found. Review recovery before retrying."
        }
        "error.permission_denied" => "Access was denied for {path}. Choose a writable directory.",
        "error.update_failed" => "The update failed. The previous application version was kept.",
        "error.unknown" => "An unexpected error occurred. Review the log for details.",
        "log.task_started" => "Task started",
        "log.task_finished" => "Task finished",
        "log.redacted" => "[REDACTED]",
        _ => return chinese(key),
    };
    Some(english)
}

fn chinese(key: &str) -> Option<&'static str> {
    Some(match key {
        "app.name" => "Steamserver-Downloader",
        "nav.download" => "下载",
        "nav.tasks" => "任务",
        "nav.settings" => "设置",
        "nav.download_page" => "下载服务端",
        "nav.tasks_page" => "任务队列",
        "nav.settings_page" => "设置",
        "page.download_subtitle" => "从精选目录选择，或手动输入 App ID",
        "page.tasks_subtitle" => "单任务执行，其余按顺序排队",
        "page.settings_subtitle" => "SteamCMD、凭据、外观与程序更新",
        "shell.portable" => "便携模式 · data/",
        "action.start_download" => "开始下载",
        "action.stop_task" => "停止任务",
        "action.open_folder" => "打开文件夹",
        "action.view_logs" => "查看日志",
        "action.logs" => "日志",
        "action.log_folder" => "日志目录",
        "action.retry" => "重试",
        "action.remove" => "移除",
        "action.save" => "保存",
        "action.cancel" => "取消",
        "action.browse" => "浏览",
        "action.back" => "上一步",
        "action.next" => "继续",
        "action.start_using" => "开始使用",
        "action.diagnostics" => "诊断",
        "action.ok" => "确定",
        "action.exit" => "退出",
        "action.refresh_versions" => "刷新版本信息",
        "action.clear_catalog_cache" => "清理元数据缓存",
        "action.test_proxy" => "测试代理",
        "action.testing_proxy" => "正在测试…",
        "action.open_location" => "打开所在目录",
        "action.auto_download" => "自动下载 / 更新",
        "action.complete_switch" => "应用新版本",
        "action.restore_previous" => "回退到更新前",
        "action.discard_staging" => "清理暂存",
        "action.handle_recovery" => "处理…",
        "action.hide_window" => "隐藏窗口",
        "action.quit_app" => "退出程序",
        "exit.title" => "关闭程序",
        "exit.body" => "选择完全退出程序，或隐藏窗口并让已开始的任务继续在后台运行。",
        "action.pause_queue" => "暂停队列",
        "action.resume_queue" => "继续队列",
        "action.add_custom" => "保存为自定义条目",
        "catalog.featured" => "精选目录",
        "catalog.custom" => "自定义条目",
        "catalog.all" => "全部条目",
        "catalog.search_placeholder" => "搜索游戏或 App ID…",
        "catalog.filter_all" => "全部",
        "catalog.filter_featured" => "精选",
        "catalog.filter_favorites" => "收藏",
        "catalog.favorite_add" => "加入收藏",
        "catalog.favorite_remove" => "取消收藏",
        "catalog.manual_app_id" => "手动 App ID",
        "catalog.app_id_example" => "例如 740",
        "catalog.install_dir_placeholder" => "服务端安装目录（可直接粘贴后回车）",
        "catalog.account_scope" => "Steam 账号（密码与 Guard 仅本次任务使用）",
        "catalog.username_placeholder" => "Steam 用户名",
        "catalog.password_placeholder" => "密码",
        "catalog.guard_placeholder" => "Steam Guard 代码",
        "catalog.advanced_closed" => "高级选项  +",
        "catalog.advanced_open" => "高级选项  −",
        "catalog.beta_branch_placeholder" => "Beta 分支（默认 public）",
        "catalog.beta_password_placeholder" => "Beta 密码（可选）",
        "catalog.offline" => "离线内置目录",
        "catalog.cache_stale" => "正在显示缓存元数据",
        "catalog.empty" => "没有匹配的服务端",
        "settings.catalog_sources" => "目录源",
        "settings.catalog_sources_hint" => "添加社区维护的清单 URL，为服务端列表补充可选条目。",
        "settings.catalog_sources_auto" => "启动时自动检查已启用的目录源",
        "catalog.source.empty" => "还没有添加目录源。添加一个清单 URL，即可从社区维护的服务器仓库补充可选服务端。",
        "catalog.source.add" => "添加源",
        "catalog.source.refresh" => "刷新",
        "catalog.source.refresh_all" => "全部刷新",
        "catalog.source.enable" => "启用",
        "catalog.source.disable" => "停用",
        "catalog.source.remove" => "删除",
        "catalog.source.name_placeholder" => "名称（可选）",
        "catalog.source.url_placeholder" => "清单 URL（https://…）",
        "catalog.source.add_title" => "添加目录源",
        "catalog.source.notice_title" => "目录源来自第三方",
        "catalog.source.notice_body" => "目录源内容由第三方维护，本应用未对其验证，仅作为元数据参考；实际下载仍以 SteamCMD 结果为准。",
        "catalog.source.notice_confirm" => "我已知晓",
        "catalog.source.never_refreshed" => "尚未刷新",
        "catalog.source.last_refresh" => "上次刷新：{time}",
        "catalog.source.status_disabled" => "已停用",
        "catalog.source.status_error" => "上次刷新失败：{detail}",
        "catalog.source.error.network" => "网络失败：{detail}",
        "catalog.source.error.json" => "清单不是有效的 JSON：{detail}",
        "catalog.source.error.validation" => "字段校验失败：{detail}",
        "catalog.source.error.kept" => "{message} 上次成功快照仍在使用。",
        "catalog.source.notice.added" => "已添加目录源「{name}」，正在刷新…",
        "catalog.source.notice.refreshed" => "目录源「{name}」已更新：{count} 条",
        "catalog.source.notice.unchanged" => "目录源「{name}」没有变化",
        "catalog.source.notice.removed" => "已删除目录源「{name}」",
        "catalog.source.notice.enabled" => "已启用目录源「{name}」",
        "catalog.source.notice.disabled" => "已停用目录源「{name}」",
        "catalog.source.notice.invalid_url" => "清单 URL 必须以 https:// 开头",
        "catalog.source.notice.save_failed" => "保存目录源失败：{detail}",
        "catalog.source.notice.duplicate_url" => "这个清单 URL 已经在列表里了",
        "catalog.source.recommended_name" => "Steamserver 社区目录（推荐）",
        "task.app_id" => "App ID",
        "task.install_dir" => "安装目录",
        "task.login" => "登录方式",
        "task.anonymous" => "匿名下载",
        "task.account" => "Steam 账号",
        "task.login_unknown" => "登录方式待确认",
        "task.branch" => "Beta 分支",
        "task.advanced" => "高级选项",
        "task.details" => "安装详情",
        "task.history" => "历史记录",
        "task.no_active" => "当前没有运行中的任务",
        "task.waiting" => "等待任务",
        "task.queued_count" => "{count} 个任务排队中",
        "task.progress" => "{downloaded} / {total}",
        "task.speed" => "{speed}/秒",
        "task.remaining" => "剩余时间：{time}",
        "task.logs" => "任务日志",
        "task.empty_tasks" => "队列里还没有任务。在「下载服务端」选好服务端后点「开始下载」。",
        "task.recovery_required" => "需要恢复处理",
        "task.recovery_hint_ready" => "排队中或已结束的任务可删除；失败、已停止或中断的匿名任务可重试。账号任务需要重新创建。",
        "task.recovery_hint_pending" => "{count} 个未完成的安装需要处理：在任务行点「处理…」决定怎么收尾。",
        "recovery.title" => "上次更新没做完",
        "recovery.body" => "更新在切换目录时中断，磁盘上还留着没写完的文件。请选择怎么收尾，程序不会替你决定。",
        "recovery.recommended" => "推荐",
        "recovery.complete_effect" => "换成新版本，保留你改过的配置。",
        "recovery.complete_detail" => "新版本成为正式目录，你改过的配置从旧版本复制过来，然后删除旧版本。执行后无法回退。",
        "recovery.restore_effect" => "回到更新前的版本，新文件留在暂存区。",
        "recovery.restore_detail" => "当前目录先挪到一边，更新前版本改名回正式目录。以后可以重新下载更新。",
        "recovery.discard_effect" => "放弃这次更新，只删掉没下完的暂存目录。",
        "recovery.discard_detail" => "暂存目录会被删除，已安装的版本保持原样。",
        "recovery.unavailable_complete" => "暂存目录和新版本都不在了，无法应用新版本。",
        "recovery.unavailable_restore" => "已经没有可用的更新前版本目录。",
        "recovery.unavailable_discard" => "更新前版本已经被挪走，只能选择应用新版本或回退到更新前。",
        "recovery.none_available" => "磁盘上已没有任何可执行的收尾方式，请查看任务日志。",
        "recovery.choose_hint" => "把鼠标移到选项上查看后果；选中其中一项后才能执行。",
        "recovery.confirm_idle" => "请先选择一项",
        "recovery.done_title" => "处理完成",
        "recovery.done_complete" => "新版本已应用，任务已标记为完成。",
        "recovery.done_restore" => "已回退到更新前版本，暂存文件保留，可稍后重试。",
        "recovery.done_discard" => "暂存文件已清理，任务记录已保留，可重试或删除。",
        "recovery.retry_blocked" => "请先在「处理…」里选择怎么收尾，再重试这个任务。",
        "recovery.not_needed" => "这个任务不需要恢复处理。",
        "recovery.start_blocked" => "该目录仍有未完成的安装恢复记录，请先点「处理…」收尾后再新建任务。",
        "recovery.retry_blocked_detail" => "目录 {path} 仍有未完成的安装恢复记录，请先点「处理…」收尾后再重试。",
        "task.auto_retry_once" => "自动重试一次",
        "version.unknown" => "版本未知",
        "version.latest" => "最新 build {build}",
        "version.latest_at" => "最新 build {build} · {time}",
        "version.latest_unavailable" => "最新版本：尚未获取（点「刷新版本」）",
        "version.local_update" => "本地 build {build} · 可更新",
        "version.local_current" => "本地 build {build} · 已是最新",
        "version.local" => "本地 build {build}",
        "version.not_installed" => "本地未安装",
        "catalog.genre_all" => "全部分类",
        "catalog.verified" => "已在 Windows 上实测",
        "catalog.unverified" => "未在 Windows 上实测：离线清单可能已过期",
        "size.unknown" => "下载体积：尚未获取（点「刷新版本」）",
        "size.exact" => "预估 {size} 磁盘空间",
        "size.range" => "预估 {min} 到 {max} 磁盘空间",
        "size.shared_only" => "预估 {size} 磁盘空间（来源未标注平台）",
        "size.shared_note" => "其中 {shared} 是来源未标注平台的内容",
        "size.disclaimer" => "预估值，来自 Steam 公开元数据，不是承诺；实际写入以 SteamCMD 为准。",
        "settings.language" => "语言",
        "settings.theme" => "主题",
        "settings.theme.system" => "跟随 Windows",
        "settings.theme.light" => "浅色",
        "settings.theme.dark" => "深色",
        "settings.steamcmd" => "SteamCMD",
        "settings.steamcmd_management" => "SteamCMD 管理",
        "settings.source" => "来源",
        "settings.steamcmd.managed" => "自动管理",
        "settings.steamcmd.manual" => "使用已有 SteamCMD",
        "settings.servers_root" => "默认服务端目录",
        "settings.server_directory" => "服务端目录",
        "settings.default_root" => "默认安装根目录",
        "settings.root_placeholder" => "留空则使用 data/servers（回车生效）",
        "settings.network" => "网络",
        "settings.proxy_server" => "代理服务器",
        "settings.proxy_placeholder" => "留空使用系统代理，例如 http://127.0.0.1:7890",
        "settings.proxy_hint" => "同时用于版本信息、SteamCMD 下载与程序更新。",
        "settings.proxy_test_success" => "代理连接测试成功。",
        "settings.proxy_test_failed" => "代理连接测试失败",
        "settings.servers_root_selected" => "服务端根目录已选择，正在保存。",
        "settings.picker_failed" => "无法打开目录选择窗口，请直接粘贴完整路径。",
        "settings.manual_source_invalid" => "手动模式需要有效的 steamcmd.exe 路径。",
        "settings.root_must_be_absolute" => "服务端根目录必须是绝对路径。",
        "settings.account_credentials" => "账号与凭据",
        "settings.save_password" => "使用 Windows DPAPI 保存密码",
        "settings.credential_hint" => "默认不保存账号；加密文件仅绑定当前 Windows 用户。",
        "settings.appearance_language" => "外观与语言",
        "settings.language.chinese" => "简体中文",
        "settings.language.english" => "English",
        "settings.appearance_hint" => "主题与语言立即生效，并写入 data/settings.json。",
        "settings.program_update" => "程序更新",
        "update.checking" => "正在检查更新…",
        "update.downloading" => "正在下载更新",
        "update.verifying" => "正在校验更新…",
        "update.available" => "发现新版本 {version}（当前 {current}）。",
        "update.up_to_date" => "已是最新版本（{version}）。",
        "update.paused" => "已暂停",
        "proxy.test_title" => "代理测试",
        "settings.manual_path_placeholder" => "steamcmd.exe 完整路径（回车生效）",
        "settings.proxy" => "代理",
        "settings.updates" => "更新",
        "settings.auto_update" => "自动检查更新",
        "settings.update_channel" => "更新通道",
        "settings.channel.stable" => "稳定版",
        "settings.channel.preview" => "预览版",
        "settings.save_username" => "保存用户名",
        "settings.about" => "关于",
        "settings.diagnostics" => "导出诊断信息",
        "settings.manual_path" => "SteamCMD 可执行文件",
        "settings.saved" => "设置已保存",
        "settings.save_failed" => "设置保存失败：{detail}",
        "settings.read_only" => "设置文件来自更新版本的结构；本次会话已保留原文件并禁用设置写入。",
        "settings.recovered_warning" => "设置文件已损坏并恢复为默认值，原文件已保留在 {path}。",
        "settings.warning_title" => "设置未能正常加载",
        "settings.error.manual_path_required" => "选择手动模式时需要填写 steamcmd.exe 的完整路径。",
        "settings.error.manual_path_absolute" => "SteamCMD 路径必须是绝对路径：{path}",
        "settings.error.manual_path_missing" => "SteamCMD 路径不存在或不是文件：{path}",
        "settings.error.root_absolute" => "服务端根目录必须是绝对路径：{path}",
        "settings.error.proxy_invalid" => "代理地址无效：{detail}",
        "settings.language_changed" => "语言已切换",
        "settings.credentials_cleared" => "已清除保存的凭据",
        "settings.password_clear_hint" => "密码留空可保留已保存密码；点击“清除保存的凭据”可删除。",
        "action.clear_credentials" => "清除保存的凭据",
        "action.choose_directory" => "选择…",
        "action.show_window" => "显示主窗口",
        "action.minimize" => "最小化",
        "action.close" => "关闭",
        "action.install_update" => "下载并安装更新",
        "action.check_updates" => "检查更新",
        "action.checking_updates" => "正在检查…",
        "action.download_update" => "下载更新",
        "action.pause_update" => "暂停下载",
        "action.resume_update" => "继续下载",
        "action.quit_and_install_update" => "退出并安装更新",
        "update.confirm_title" => "更新已就绪",
        "update.confirm_body" => "当前有任务正在运行。可等待当前任务结束后安装，停止全部任务并立即更新，或取消并继续使用。",
        "update.wait_task" => "等待当前任务",
        "update.stop_all" => "停止全部并更新",
        "update.cancel" => "取消",
        "steam.conflict_title" => "Steam 客户端正在运行",
        "steam.conflict_body" => "SteamCMD 登录同一账号时可能把桌面 Steam 客户端踢下线。确认可以接受时再继续。",
        "steam.conflict_continue" => "仍然继续",
        "steam.conflict_cancel" => "取消任务",
        "update.result.completed_title" => "更新已完成",
        "update.result.completed_body" => "程序已更新到 {version}。",
        "update.result.rolled_back_title" => "更新已回滚",
        "update.result.rolled_back_body" => "新版本未通过启动健康检查，已恢复为原版本 {version}。原因：{reason}",
        "update.result.failed_title" => "更新失败",
        "update.result.failed_body" => "更新未完成。原因：{reason}",
        "update.result.unknown_reason" => "未记录具体原因",
        "action.show_previous_logs" => "显示历史日志",
        "action.hide_logs" => "隐藏历史日志",
        "task.no_logs" => "（暂无日志）",
        "task.log_history" => "日志历史",
        "notice.operation_failed" => "操作失败",
        "notice.ready" => "就绪",
        "notice.ready_to_choose" => "选择服务端后即可创建下载任务。",
        "notice.custom_saved" => "自定义条目已保存",
        "notice.custom_deleted" => "已删除自定义条目 App {id}",
        "notice.interrupted_tasks" => "{count} 个中断任务需要恢复处理",
        "notice.task_removed" => "已删除任务记录：{name}",
        "notice.pending_recoveries" => "发现 {count} 个未完成的安装。请在任务页点「处理…」决定怎么收尾。",
        "notice.queue_paused" => "队列已暂停",
        "notice.catalog_cache_cleared" => "已清理 {count} 条元数据缓存。",
        "notice.versions_updated" => "已更新 {count} 个服务端的版本信息。",
        "notice.versions_partial" => "已更新 {fetched} 个服务端，{failed} 个暂时取不到。",
        "notice.versions_unavailable" => "版本信息暂时取不到，已保留上次结果。",
        "notice.versions_not_saved" => "版本信息已更新到内存，但写入失败：{detail}",
        "notice.favorite_save_failed" => "收藏保存失败：{detail}",
        "notice.choose_server_first" => "先在上方选择一个服务端，再选择安装目录。",
        "notice.choose_server_to_edit_dir" => "先选择一个服务端，再填写安装目录。",
        "notice.install_dir_empty" => "安装目录不能为空。",
        "notice.install_dir_saved" => "安装目录已保存：{path}",
        "notice.picker_failed" => "无法打开目录选择窗口，请直接粘贴完整路径。",
        "notice.no_server_selected" => "尚未选择服务端。",
        "notice.not_installed_at" => "该服务端还没有安装到 {path}。",
        "notice.open_failed_copied" => "打开失败：{error}｜路径已复制到剪贴板：{path}",
        "notice.open_failed" => "打开失败：{error}｜路径：{path}",
        "notice.log_opened" => "已打开日志：{path}",
        "notice.log_dir_opened" => "已打开日志目录：{path}",
        "notice.credentials_not_saved" => "（凭据未写入：{detail}）",
        "notice.queue_quarantined" => "任务队列文件已损坏，已隔离到 {path} 并新建空队列。",
        "notice.stall_warning" => "已连续 10 分钟没有有效进展，连接可能中断；可以继续等待，或停止当前任务。",
        "notice.steam_client_running" => "检测到 Steam 客户端正在运行；同一账号可能被 SteamCMD 踢下线，如不想继续可停止当前任务。",
        "notice.settings_warning" => "{message}",
        "notice.latest_release" => "最新发布版本：{version}",
        "notice.update_ready" => "更新 {version} 已校验：{path}。退出后将自动替换。",
        "notice.updater_unavailable" => "当前构建暂未接入更新安装",
        "notice.window_restored" => "已从任务栏恢复窗口",
        "notice.window_hidden" => "窗口已隐藏，可通过托盘图标恢复。",
        "notice.window_minimized" => "窗口已最小化；再次启动程序会恢复当前实例。",
        "error.invalid_install_dir" => "请输入非空的安装目录。",
        "error.install_dir_must_be_absolute" => "安装目录必须是绝对路径：{path}",
        "error.builtin_catalog_cannot_delete" => "App {id} 是内置精选条目，不能删除。",
        "error.account_retry_requires_new_task" => "账号任务不会保存 Steam Guard 或一次性凭据，重试时无法重新提供。请新建任务并重新输入凭据。",
        "error.anonymous_rejected" => "该服务端不允许匿名下载。请把登录方式切换为「Steam 账号」，输入账号信息后新建任务。",
        "error.command_worker_failed" => "命令处理失败，请重启应用。",
        "dialog.pick_install_dir" => "选择服务端安装目录",
        "dialog.pick_servers_root" => "选择服务端根目录",
        "dialog.pick_steamcmd" => "选择 steamcmd.exe",
        "first_run.welcome" => "欢迎使用",
        "first_run.welcome_body" => "用 SteamCMD 下载、更新和校验服务端文件。程序不启动服务端。",
        "first_run.source" => "选择 SteamCMD 来源",
        "first_run.source_body" => "自动管理模式会从 Valve 官方地址下载；已有安装也可以直接指定。",
        "first_run.directory" => "选择默认服务端目录",
        "first_run.directory_body" => "服务端默认放在所选目录下，每个 App 使用独立子目录。",
        "first_run.finish" => "完成",
        "first_run.finish_body" => "以后可以在设置页修改来源、目录、代理与外观。",
        "status.queued" => "排队中",
        "status.preparing" => "准备中",
        "status.downloading" => "下载中",
        "status.verifying" => "校验中",
        "status.finalizing" => "收尾中",
        "status.completed" => "已完成",
        "status.failed" => "失败",
        "status.stopped" => "已停止",
        "status.interrupted" => "已中断",
        "status.paused" => "队列已暂停",
        "status.connected" => "已连接",
        "status.verified" => "已验证",
        "status.not_checked" => "未检查更新",
        "error.data_dir_readonly" => "数据目录不可写：{path}。请选择其他数据目录。",
        "error.settings_corrupt" => "设置文件已损坏并恢复为默认值，原文件已保留备份。",
        "error.settings_save_failed" => "设置保存失败：{detail}",
        "error.catalog_corrupt" => "目录数据已损坏，当前使用内置离线目录。",
        "error.catalog_save_failed" => "目录保存失败：{detail}",
        "error.invalid_app_id" => "请输入大于零的 App ID。",
        "error.duplicate_task" => "该 App ID 已有运行中或排队中的任务。",
        "error.task_not_found" => "任务已不存在。",
        "error.only_queued_remove" => "只能移除尚未开始的任务。",
        "error.task_not_retryable" => "该任务当前不能重试。",
        "error.invalid_transition" => "任务状态发生了意外变化（{from} → {to}）。",
        "error.steamcmd_missing" => "未找到 SteamCMD，请在设置中选择 steamcmd.exe。",
        "error.steamcmd_failed" => "SteamCMD 退出码为 {code}，请查看任务日志。",
        "error.disk_space" => "磁盘空间不足，至少需要 {required}。",
        "error.path_not_empty" => "安装目录非空。请先备份或更换目录。",
        "error.network" => "网络请求失败，已有缓存仍可继续使用。",
        "error.timeout" => "操作超时，请检查连接后重试。",
        "error.staging_recovery" => "发现未完成的安装，请先处理恢复项再重试。",
        "error.permission_denied" => "无权访问 {path}，请选择可写目录。",
        "error.update_failed" => "更新失败，已保留原应用程序版本。",
        "error.unknown" => "发生意外错误，请查看日志了解详情。",
        "log.task_started" => "任务开始",
        "log.task_finished" => "任务结束",
        "log.redacted" => "[已脱敏]",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "steamserver-i18n-{}-{}-{n}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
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

    #[test]
    fn builtin_chinese_and_english_cover_critical_ui() {
        let zh = I18n::new("zh-CN");
        let en = I18n::new("en-US");
        assert_eq!(zh.t("action.start_download"), "开始下载");
        assert_eq!(en.t("action.start_download"), "Start download");
        assert_eq!(zh.t("status.downloading"), "下载中");
        assert_eq!(en.t("status.downloading"), "Downloading");
        assert_eq!(
            en.t("settings.auto_update"),
            "Check for updates automatically"
        );
        assert_eq!(
            zh.t("error.network"),
            "网络请求失败，已有缓存仍可继续使用。"
        );
        assert_eq!(
            en.t("error.network"),
            "Network request failed. Existing cached data remains available."
        );
        assert_eq!(zh.t("action.handle_recovery"), "处理…");
        assert_eq!(en.t("action.handle_recovery"), "Handle…");
        assert_eq!(zh.t("recovery.title"), "上次更新没做完");
        assert_eq!(en.t("recovery.title"), "Installation unfinished");
        assert_eq!(zh.t("notice.task_removed"), "已删除任务记录：{name}");
        assert_eq!(en.t("notice.task_removed"), "Task record removed: {name}");
        assert_eq!(zh.t("update.confirm_title"), "更新已就绪");
        assert_eq!(en.t("update.confirm_title"), "Update is ready");
        assert_eq!(zh.t("update.wait_task"), "等待当前任务");
        assert_eq!(en.t("update.stop_all"), "Stop all and update");
    }

    #[test]
    fn settings_and_setup_hints_have_english_text() {
        let zh = I18n::new("zh-CN");
        let en = I18n::new("en-US");
        for key in [
            "settings.saved",
            "settings.servers_root_selected",
            "settings.picker_failed",
            "settings.manual_source_invalid",
            "settings.root_must_be_absolute",
            "status.not_checked",
        ] {
            assert_ne!(zh.t(key), key, "{key} should resolve");
            assert_ne!(en.t(key), zh.t(key), "{key} should be localized");
            assert!(
                !en.t(key)
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{key} leaked Chinese text: {}",
                en.t(key)
            );
        }
    }

    #[test]
    fn language_code_normalization() {
        assert_eq!(Language::from_code("en"), Language::EnUs);
        assert_eq!(Language::from_code("EN_us"), Language::EnUs);
        assert_eq!(Language::from_code("en-GB"), Language::EnUs);
        assert_eq!(Language::from_code("zh-TW"), Language::ZhCn);
        assert_eq!(Language::from_code("unknown"), Language::ZhCn);
    }

    /// Every string that can put a byte count on screen has to read as an
    /// estimate, and the disclaimer has to exist in both languages. A figure
    /// without that framing is read as a promise the app cannot keep.
    #[test]
    fn every_size_string_is_framed_as_an_estimate() {
        let zh = I18n::new("zh-CN");
        let en = I18n::new("en-US");
        for key in ["size.exact", "size.range", "size.shared_only"] {
            assert_ne!(zh.t(key), key, "{key} should resolve");
            assert_ne!(en.t(key), zh.t(key), "{key} should be localized");
            assert!(
                zh.t(key).contains("预估"),
                "{key} must say it is an estimate: {}",
                zh.t(key)
            );
            assert!(
                en.t(key).to_lowercase().contains("estimated"),
                "{key} must say it is an estimate: {}",
                en.t(key)
            );
        }
        for key in ["size.disclaimer", "size.shared_note", "size.unknown"] {
            assert_ne!(zh.t(key), key, "{key} should resolve");
            assert_ne!(en.t(key), zh.t(key), "{key} should be localized");
            assert!(
                !en.t(key)
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{key} leaked Chinese text: {}",
                en.t(key)
            );
        }
        assert!(zh.t("size.disclaimer").contains("不是承诺"));
        assert!(en.t("size.disclaimer").contains("not a guarantee"));
    }

    #[test]
    fn external_translation_overrides_builtin() {
        let temp = TempDir::new();
        let path = temp.0.join("zh-cn.json");
        fs::write(
            &path,
            r#"{"name":"简体中文（覆盖）","code":"zh-CN","translations":{"action.save":"Enregistrer"}}"#,
        )
        .unwrap();
        let mut i18n = I18n::new("zh-CN");
        i18n.load_external_dir(&temp.0).unwrap();
        assert_eq!(i18n.t("action.save"), "Enregistrer");
        assert_eq!(i18n.t("action.cancel"), "取消");
        assert!(i18n.has_external("action.save"));
        assert_eq!(i18n.external_source(), Some(path.as_path()));
    }

    #[test]
    fn packs_for_other_languages_are_not_merged() {
        let temp = TempDir::new();
        fs::write(
            temp.0.join("fr.json"),
            r#"{"name":"Français","code":"fr-FR","translations":{"action.save":"Enregistrer"}}"#,
        )
        .unwrap();
        let mut i18n = I18n::new("zh-CN");
        i18n.load_external_dir(&temp.0).unwrap();
        // A pack for another language must not override the selected one.
        assert_eq!(i18n.t("action.save"), "保存");
        assert!(!i18n.has_external("action.save"));
        assert_eq!(i18n.warnings().len(), 1);
    }

    #[test]
    fn missing_external_key_falls_back_to_selected_builtin() {
        let mut i18n = I18n::new("en-US");
        i18n.extend(BTreeMap::from([(
            "action.save".into(),
            "Custom save".into(),
        )]));
        assert_eq!(i18n.t("action.save"), "Custom save");
        // A missing external key uses the selected built-in language.
        assert_eq!(i18n.t("action.cancel"), "Cancel");
        // Unknown keys resolve to their key rather than blank UI text.
        assert_eq!(i18n.t("missing.key"), "missing.key");
    }

    #[test]
    fn malformed_external_pack_is_reported_and_ignored() {
        let temp = TempDir::new();
        fs::write(temp.0.join("bad.json"), b"not-json").unwrap();
        let mut i18n = I18n::new("en-US");
        i18n.load_external_dir(&temp.0).unwrap();
        assert_eq!(i18n.t("action.save"), "Save");
        assert_eq!(i18n.warnings().len(), 1);
        assert!(i18n.external_source().is_none());
    }

    #[test]
    fn invalid_language_pack_fields_are_rejected() {
        assert!(parse_language_pack(b"[]").is_err());
        assert!(parse_language_pack(br#"{"code":"fr"}"#).is_err());
        assert!(parse_language_pack(br#"{"name":"French"}"#).is_err());
        assert!(parse_language_pack(br#"{"name":"","code":"fr","translations":{}}"#).is_err());
        assert!(
            parse_language_pack(br#"{"name":"French","code":"fr","translations":[]}"#).is_err()
        );
    }

    #[test]
    fn placeholder_substitution_preserves_unknown_placeholders() {
        let i18n = I18n::new("en-US");
        let text = i18n.format(
            "task.progress",
            &[("downloaded", "2 GB"), ("total", "5 GB")],
        );
        assert_eq!(text, "2 GB / 5 GB");
        assert_eq!(
            i18n.format("error.steamcmd_failed", &[("code", "7")]),
            "SteamCMD exited with code 7. Review the task log."
        );
        assert_eq!(
            i18n.format("error.network", &[("unused", "x")]),
            i18n.t("error.network")
        );
    }

    #[test]
    fn all_task_statuses_are_translated() {
        use crate::tasks::TaskStatus;
        let zh = I18n::new("zh-CN");
        let en = I18n::new("en-US");
        for status in [
            TaskStatus::Queued,
            TaskStatus::Preparing,
            TaskStatus::Downloading,
            TaskStatus::Verifying,
            TaskStatus::Finalizing,
            TaskStatus::Completed,
            TaskStatus::Failed,
            TaskStatus::Stopped,
            TaskStatus::Interrupted,
        ] {
            assert_ne!(zh.task_status(status), "status.unknown");
            assert_ne!(en.task_status(status), "status.unknown");
            assert_ne!(zh.task_status(status), en.task_status(status));
        }
    }

    #[test]
    fn error_resolver_handles_known_and_unknown_errors() {
        let i18n = I18n::new("en-US");
        assert_eq!(i18n.error("network"), i18n.t("error.network"));
        assert_eq!(i18n.error("brand_new_error"), i18n.t("error.unknown"));
    }

    #[test]
    fn missing_locale_directory_is_not_an_error() {
        let temp = TempDir::new();
        let mut i18n = I18n::default();
        i18n.load_external_dir(&temp.0.join("absent")).unwrap();
        assert!(i18n.warnings().is_empty());
        assert!(i18n.external_source().is_none());
    }

    #[test]
    fn catalog_source_keys_are_localized_in_both_languages() {
        let zh = I18n::new("zh-CN");
        let en = I18n::new("en-US");
        for key in [
            "settings.catalog_sources",
            "settings.catalog_sources_hint",
            "settings.catalog_sources_auto",
            "catalog.source.empty",
            "catalog.source.add",
            "catalog.source.refresh",
            "catalog.source.refresh_all",
            "catalog.source.enable",
            "catalog.source.disable",
            "catalog.source.remove",
            "catalog.source.name_placeholder",
            "catalog.source.url_placeholder",
            "catalog.source.add_title",
            "catalog.source.notice_title",
            "catalog.source.notice_body",
            "catalog.source.notice_confirm",
            "catalog.source.never_refreshed",
            "catalog.source.last_refresh",
            "catalog.source.status_disabled",
            "catalog.source.status_error",
            "catalog.source.error.network",
            "catalog.source.error.json",
            "catalog.source.error.validation",
            "catalog.source.error.kept",
            "catalog.source.notice.added",
            "catalog.source.notice.refreshed",
            "catalog.source.notice.unchanged",
            "catalog.source.notice.removed",
            "catalog.source.notice.enabled",
            "catalog.source.notice.disabled",
            "catalog.source.notice.invalid_url",
            "catalog.source.notice.save_failed",
            "catalog.source.notice.duplicate_url",
            "catalog.source.recommended_name",
        ] {
            assert_ne!(zh.t(key), key, "{key} should resolve in Chinese");
            assert_ne!(en.t(key), key, "{key} should resolve in English");
            assert_ne!(zh.t(key), en.t(key), "{key} should be localized");
            assert!(
                !en.t(key)
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{key} leaked Chinese text: {}",
                en.t(key)
            );
        }
    }

    #[test]
    fn app_keys_exist_in_both_builtin_languages() {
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
        let pattern = Regex::new(
            r#"(?:\.i18n\s*\.t|\bi18n\s*\.t|\.i18n\s*\.format|\bi18n\s*\.format|\btext)\(\s*"([^"]+)""#,
        )
        .unwrap();
        let keys = pattern
            .captures_iter(&code)
            .map(|capture| capture[1].to_owned())
            .collect::<BTreeSet<_>>();
        assert!(!keys.is_empty());
        for key in keys {
            assert!(
                builtin(Language::EnUs, &key).is_some(),
                "missing English key: {key}"
            );
            assert!(chinese(&key).is_some(), "missing Chinese key: {key}");
        }
    }
}
