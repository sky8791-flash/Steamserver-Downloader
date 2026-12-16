//! Portable paths, settings persistence, and data-directory initialization.
//!
//! Settings are replaced with a same-directory rename. Corrupt files are kept
//! beside the settings file so the user can recover them without losing data.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SETTINGS_FILE: &str = "settings.json";
pub const CATALOG_FILE: &str = "catalog.json";
pub const TASKS_FILE: &str = "tasks.json";
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamCmdSource {
    Manual,
    Managed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub schema_version: u32,
    pub language: String,
    pub theme: Theme,
    pub steamcmd_source: SteamCmdSource,
    pub steamcmd_path: Option<PathBuf>,
    pub servers_root: Option<PathBuf>,
    pub save_username: bool,
    /// Auto-update switch; JSON uses `autoUpdate` and reads legacy `checkUpdates`.
    #[serde(alias = "checkUpdates")]
    pub auto_update: bool,
    pub update_channel: UpdateChannel,
    pub last_selected_app_id: Option<u32>,
    pub favorites: BTreeSet<u32>,
    pub last_catalog_filter: i32,
    pub last_page: i32,
    pub window_width: u32,
    pub window_height: u32,
    pub window_maximized: bool,
    pub proxy_url: Option<String>,
    /// Set only after the first-run choice has been persisted.
    pub setup_complete: bool,
    pub last_catalog_refresh: Option<u64>,
    /// Install directory the operator picked for one App ID ("选择…"). Without
    /// this the picker would only survive until the next game selection.
    pub install_overrides: BTreeMap<String, PathBuf>,
    /// Check enabled catalog sources once at startup.
    pub catalog_sources_auto_check: bool,
    /// The third-party source notice is shown once and then remembered.
    pub catalog_sources_notice_acknowledged: bool,
    /// The recommended catalog source has been offered once; deleting it must
    /// not bring it back on the next launch.
    pub catalog_recommended_seeded: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            language: "zh-CN".into(),
            theme: Theme::System,
            steamcmd_source: SteamCmdSource::Managed,
            steamcmd_path: None,
            servers_root: None,
            save_username: false,
            auto_update: true,
            update_channel: UpdateChannel::Stable,
            last_selected_app_id: None,
            favorites: BTreeSet::new(),
            last_catalog_filter: 0,
            last_page: 0,
            window_width: 1100,
            window_height: 720,
            window_maximized: false,
            proxy_url: None,
            setup_complete: true,
            last_catalog_refresh: None,
            install_overrides: BTreeMap::new(),
            catalog_sources_auto_check: true,
            catalog_sources_notice_acknowledged: false,
            catalog_recommended_seeded: false,
        }
    }
}

impl Settings {
    pub fn steamcmd_dir(&self, paths: &DataPaths) -> PathBuf {
        self.steamcmd_path
            .clone()
            .unwrap_or_else(|| paths.steamcmd_dir())
    }

    pub fn servers_root(&self, paths: &DataPaths) -> PathBuf {
        self.servers_root
            .clone()
            .unwrap_or_else(|| paths.servers_dir())
    }

    /// Keep a corrupt or hand-edited window size from producing an unusable
    /// window. Values are logical pixels; the UI enforces the same minimums.
    pub fn normalized_window_size(&self) -> (f32, f32) {
        (
            self.window_width.clamp(980, 3840) as f32,
            self.window_height.clamp(640, 2160) as f32,
        )
    }

    /// A single optional proxy is shared by metadata, SteamCMD bootstrap and
    /// update requests. Empty input means "use the system default".
    pub fn normalized_proxy_url(&self) -> Option<String> {
        self.proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }
}

/// Validate a proxy before it is persisted. reqwest accepts HTTP and HTTPS
/// forward proxies with the default feature set; rejecting anything else here
/// keeps an unsupported URL from silently disabling all network features.
pub fn validate_proxy_url(value: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value.trim())
        .map_err(|error| format!("proxy URL is invalid: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("proxy must use http:// or https:// and include a host".into());
    }
    reqwest::Proxy::all(value.trim())
        .map(|_| ())
        .map_err(|error| format!("proxy URL is invalid: {error}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    root: PathBuf,
}

impl DataPaths {
    /// Build paths from the executable location, never the process working dir.
    pub fn from_executable(exe: PathBuf) -> Self {
        let base = exe
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::from_root(base)
    }

    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.data_dir().join(SETTINGS_FILE)
    }

    pub fn tasks_file(&self) -> PathBuf {
        self.data_dir().join(TASKS_FILE)
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.data_dir().join("credentials.bin")
    }

    pub fn locales_dir(&self) -> PathBuf {
        self.data_dir().join("locales")
    }

    pub fn catalog_dir(&self) -> PathBuf {
        self.data_dir().join("catalog")
    }

    pub fn catalog_file(&self) -> PathBuf {
        self.catalog_dir().join(CATALOG_FILE)
    }

    pub fn catalog_cache_dir(&self) -> PathBuf {
        self.catalog_dir().join("cache")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir().join("logs")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.data_dir().join("updates")
    }

    pub fn updater_dir(&self) -> PathBuf {
        self.data_dir().join("updater")
    }

    pub fn steamcmd_dir(&self) -> PathBuf {
        self.data_dir().join("steamcmd")
    }

    pub fn servers_dir(&self) -> PathBuf {
        self.data_dir().join("servers")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.servers_dir().join(".staging")
    }

    /// Create the documented portable layout. Explicit paths in settings may
    /// live elsewhere and are validated by their owning subsystem.
    pub fn initialize(&self) -> io::Result<()> {
        for dir in [
            self.locales_dir(),
            self.catalog_cache_dir(),
            self.logs_dir(),
            self.updates_dir(),
            self.updater_dir(),
            self.steamcmd_dir(),
            self.staging_dir(),
        ] {
            fs::create_dir_all(&dir)?;
        }
        probe_writable(&self.data_dir())
    }
}

/// Prove that the directory can actually be written, not just created.
pub fn probe_writable(dir: &Path) -> io::Result<()> {
    let nonce = format!(
        ".write-probe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let probe = dir.join(nonce);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(b"probe")?;
        file.flush()
    })();
    let _ = fs::remove_file(&probe);
    result
}

#[derive(Debug, Clone)]
pub struct LoadedSettings {
    pub settings: Settings,
    /// A damaged file was quarantined and defaults are in use.
    pub recovered: bool,
    pub recovery_path: Option<PathBuf>,
    /// A newer-schema file was left untouched; this session must not save over it.
    pub read_only: bool,
    pub warning: Option<String>,
}

pub fn load_settings(path: &Path) -> io::Result<LoadedSettings> {
    match fs::read(path) {
        Ok(bytes) => {
            let raw = match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(raw) => raw,
                Err(error) => {
                    let recovery_path = quarantine_corrupt(path, &bytes)?;
                    return Ok(LoadedSettings {
                        settings: Settings::default(),
                        recovered: true,
                        recovery_path: Some(recovery_path.clone()),
                        read_only: false,
                        warning: Some(format!(
                            "settings were corrupt and have been reset ({error}); backup: {}",
                            recovery_path.display()
                        )),
                    });
                }
            };
            let schema = raw
                .get("schemaVersion")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(u64::from(SETTINGS_SCHEMA_VERSION));
            if schema > u64::from(SETTINGS_SCHEMA_VERSION) {
                return Ok(LoadedSettings {
                    settings: Settings::default(),
                    recovered: false,
                    recovery_path: None,
                    read_only: true,
                    warning: Some(format!(
                        "settings use newer schema version {schema}; the file was left untouched and settings are read-only in this session"
                    )),
                });
            }
            match serde_json::from_value::<Settings>(raw) {
                Ok(settings) => Ok(LoadedSettings {
                    settings,
                    recovered: false,
                    recovery_path: None,
                    read_only: false,
                    warning: None,
                }),
                Err(error) => {
                    let recovery_path = quarantine_corrupt(path, &bytes)?;
                    Ok(LoadedSettings {
                        settings: Settings::default(),
                        recovered: true,
                        recovery_path: Some(recovery_path.clone()),
                        read_only: false,
                        warning: Some(format!(
                            "settings were corrupt and have been reset ({error}); backup: {}",
                            recovery_path.display()
                        )),
                    })
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(LoadedSettings {
            settings: Settings::default(),
            recovered: false,
            recovery_path: None,
            read_only: false,
            warning: None,
        }),
        Err(error) => Err(error),
    }
}

/// Parse without touching the source file, useful for diagnostics and tests.
pub fn parse_settings(bytes: &[u8]) -> Result<Settings, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// Serialize and flush first, then atomically replace the destination.
/// `fsync` is attempted on supported filesystems; unsupported sync errors on
/// directories are ignored because the rename has already succeeded.
pub fn save_settings(path: &Path, settings: &Settings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    atomic_write(path, &bytes)
}

/// Atomic JSON replacement shared by the task/catalog persistence layers.
/// The temporary file is in the same directory and replaces via rename.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_existing(path, bytes)
}

/// Publish a fully synced same-directory temporary file, retaining the old
/// file until publication succeeds. If publication fails, the old file is
/// restored; if restoration itself fails, its backup path is reported.
pub fn replace_existing(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::fsutil::replace_existing(path, bytes)
}

/// Create a new file without replacing an existing path. Used for corruption
/// evidence, where overwriting an earlier backup would destroy user data.
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()
}

/// Copy the damaged bytes into `settings.json.corrupt-<stamp>` and then remove
/// the unusable original, so the next `save_settings` starts from a clean path
/// instead of silently overwriting evidence of the corruption.
fn quarantine_corrupt(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let recovery = path.with_file_name(format!("{name}.corrupt-{stamp}"));
    let mut suffix = 1_u32;
    let recovery = loop {
        let candidate = if suffix == 1 {
            recovery.clone()
        } else {
            path.with_file_name(format!("{name}.corrupt-{stamp}-{suffix}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                file.flush()?;
                file.sync_all()?;
                break candidate;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && suffix < 1000 => {
                suffix += 1;
            }
            Err(error) => return Err(error),
        }
    };
    // Only drop the source once the copy is durable; a failed copy keeps the
    // damaged file in place rather than losing it.
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(recovery)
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
                "steamserver-config-{}-{}-{n}",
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

    #[test]
    fn paths_use_executable_parent_and_keep_layout() {
        let exe = PathBuf::from(r"C:\Apps\Steamserver-Downloader\Steamserver-Downloader.exe");
        let paths = DataPaths::from_executable(exe);
        assert_eq!(
            paths.data_dir(),
            Path::new(r"C:\Apps\Steamserver-Downloader\data")
        );
        assert_eq!(
            paths.settings_file(),
            paths.data_dir().join("settings.json")
        );
        assert_eq!(paths.catalog_cache_dir(), paths.catalog_dir().join("cache"));
        assert_eq!(paths.staging_dir(), paths.servers_dir().join(".staging"));
    }

    #[test]
    fn initialize_creates_portable_directories() {
        let temp = TempDir::new();
        let paths = DataPaths::from_root(&temp.0);
        paths.initialize().unwrap();
        for dir in [
            paths.locales_dir(),
            paths.catalog_dir(),
            paths.logs_dir(),
            paths.steamcmd_dir(),
            paths.updates_dir(),
            paths.updater_dir(),
            paths.servers_dir(),
        ] {
            assert!(dir.is_dir(), "{}", dir.display());
        }
        assert_eq!(fs::read_dir(paths.data_dir()).unwrap().count(), 7);
    }

    #[test]
    fn settings_round_trip_and_defaults_for_missing_fields() {
        let temp = TempDir::new();
        let path = temp.0.join("settings.json");
        let settings = Settings {
            language: "en-US".into(),
            steamcmd_source: SteamCmdSource::Manual,
            theme: Theme::Dark,
            steamcmd_path: Some(PathBuf::from(r"D:\SteamCMD")),
            window_width: 900,
            favorites: BTreeSet::from([740]),
            last_catalog_filter: 2,
            auto_update: false,
            ..Settings::default()
        };
        save_settings(&path, &settings).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded.settings, settings);
        assert!(!loaded.recovered);

        let parsed = parse_settings(br#"{"language":"zh-CN"}"#).unwrap();
        assert_eq!(parsed.language, "zh-CN");
        assert_eq!(parsed.theme, Theme::System);
        assert_eq!(parsed.window_width, 1100);
        assert_eq!(parsed.steamcmd_source, SteamCmdSource::Managed);
        assert!(parsed.favorites.is_empty());
        assert_eq!(parsed.last_catalog_filter, 0);
    }

    #[test]
    fn proxy_validation_accepts_forward_proxies_and_rejects_other_schemes() {
        validate_proxy_url("http://127.0.0.1:7890").unwrap();
        validate_proxy_url("https://proxy.example:8443").unwrap();
        for invalid in ["", "127.0.0.1:7890", "socks5://127.0.0.1:7890", "http://"] {
            assert!(validate_proxy_url(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn legacy_settings_open_first_run_once_and_remember_completion() {
        let parsed = parse_settings(br#"{"language":"zh-CN"}"#).unwrap();
        // Existing users did not have this field; do not surprise them with a
        // guide after an upgrade. A genuinely missing settings file is handled
        // by the application as a fresh install.
        assert!(parsed.setup_complete);
        let mut settings = parsed;
        settings.setup_complete = true;
        let temp = TempDir::new();
        let path = temp.0.join("settings.json");
        save_settings(&path, &settings).unwrap();
        assert!(load_settings(&path).unwrap().settings.setup_complete);
    }

    #[test]
    fn corrupt_settings_are_quarantined_without_data_loss() {
        let temp = TempDir::new();
        let path = temp.0.join("settings.json");
        fs::write(&path, b"{ definitely broken").unwrap();
        let loaded = load_settings(&path).unwrap();
        assert!(loaded.recovered);
        assert_eq!(loaded.settings, Settings::default());
        assert!(!path.exists());
        let recovery = loaded.recovery_path.unwrap();
        assert_eq!(fs::read(recovery).unwrap(), b"{ definitely broken");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn repeated_corruption_keeps_all_backups() {
        let temp = TempDir::new();
        let path = temp.0.join("settings.json");
        fs::write(&path, b"bad-one").unwrap();
        let first = load_settings(&path).unwrap().recovery_path.unwrap();
        fs::write(&path, b"bad-two").unwrap();
        let second = load_settings(&path).unwrap().recovery_path.unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(first).unwrap(), b"bad-one");
        assert_eq!(fs::read(second).unwrap(), b"bad-two");
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_cleans_temp() {
        let temp = TempDir::new();
        let path = temp.0.join("nested/value.json");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"second");
        assert_eq!(fs::read_dir(temp.0.join("nested")).unwrap().count(), 1);
    }

    #[test]
    fn replacement_preserves_old_file_until_success() {
        let temp = TempDir::new();
        let path = temp.0.join("value.json");
        fs::write(&path, b"old").unwrap();
        replace_existing(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(replace_existing(&path, b"unsafe").is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn custom_roots_override_portable_defaults() {
        let temp = TempDir::new();
        let paths = DataPaths::from_root(&temp.0);
        let settings = Settings {
            steamcmd_path: Some(PathBuf::from("tools/steamcmd")),
            servers_root: Some(PathBuf::from("games")),
            ..Settings::default()
        };
        assert_eq!(
            settings.steamcmd_dir(&paths),
            PathBuf::from("tools/steamcmd")
        );
        assert_eq!(settings.servers_root(&paths), PathBuf::from("games"));
    }

    #[test]
    fn auto_update_serializes_with_ui_aligned_camel_case() {
        let settings = Settings {
            auto_update: false,
            ..Settings::default()
        };
        let json = serde_json::to_value(settings).unwrap();
        assert_eq!(json["autoUpdate"], false);
        assert!(json.get("auto_update").is_none());
        let loaded: Settings = serde_json::from_value(json).unwrap();
        assert!(!loaded.auto_update);
        // Legacy pre-UI check_updates files remain readable.
        let legacy: Settings = serde_json::from_str(r#"{"checkUpdates":false}"#).unwrap();
        assert!(!legacy.auto_update);
    }

    #[test]
    fn future_settings_schema_is_preserved_and_marked_read_only() {
        let temp = TempDir::new();
        let path = temp.0.join(SETTINGS_FILE);
        let original = br#"{"schemaVersion":99,"futureField":true}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert!(loaded.read_only);
        assert!(!loaded.recovered);
        assert!(loaded.recovery_path.is_none());
        assert!(loaded
            .warning
            .as_deref()
            .is_some_and(|text| text.contains("99")));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn corrupt_settings_report_recovery_path() {
        let temp = TempDir::new();
        let path = temp.0.join(SETTINGS_FILE);
        fs::write(&path, b"{not json").unwrap();
        let loaded = load_settings(&path).unwrap();
        assert!(loaded.recovered);
        assert!(!loaded.read_only);
        let backup = loaded.recovery_path.unwrap();
        assert!(backup.is_file());
        assert!(loaded
            .warning
            .as_deref()
            .is_some_and(|text| text.contains(&backup.display().to_string())));
    }
}
