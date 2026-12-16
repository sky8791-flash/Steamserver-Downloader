//! Featured/custom catalog, persistent metadata cache, and offline snapshot.
//!
//! This module performs no network I/O. A backend fetches remote metadata and
//! calls [`Catalog::cache_metadata`]; empty/error responses therefore never
//! erase the last usable cache or the embedded featured snapshot.

use crate::config::{atomic_write, DataPaths};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CACHE_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;

/// How long a fetched public build id stays usable before it is looked up again.
pub const VERSION_TTL_SECONDS: u64 = 6 * 60 * 60;

/// Generation of the embedded featured list.
///
/// The featured list is code, not user data: it ships with the binary. A stored
/// catalog from an older generation (or one written before a seed fix) must be
/// replaced, otherwise a corrected seed list would never reach an existing
/// installation. Bumping this constant is what publishes a new list.
pub const FEATURED_REVISION: u32 = 3;

/// Upper bound on the number of entries one remote manifest may declare.
pub const MAX_SOURCE_ENTRIES: usize = 2000;

/// Upper bound on the size of one remote manifest body.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// The catalog source offered on first launch. It points at a manifest kept in
/// this project's own repository; the app only offers it, the operator decides
/// whether to enable it.
pub const RECOMMENDED_SOURCE_URL: &str =
    "https://raw.githubusercontent.com/sky8791-flash/Steamserver-Downloader/main/catalog/community-servers.json";

/// Repository path of the manifest behind [`RECOMMENDED_SOURCE_URL`]; tests
/// parse the very file that URL serves.
pub const RECOMMENDED_SOURCE_PATH: &str = "catalog/community-servers.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceErrorKind {
    Network,
    Json,
    Validation,
}

/// One failed manifest fetch. The kind selects the localized wrapper; `detail`
/// carries the concrete reason (HTTP status, parse position, entry number).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError {
    pub kind: SourceErrorKind,
    pub detail: String,
}

impl SourceError {
    pub fn new(kind: SourceErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest exceeds {0} bytes")]
    TooLarge(usize),
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("validation failed: {0}")]
    Validation(String),
}

impl From<ManifestError> for SourceError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::TooLarge(size) => Self::new(
                SourceErrorKind::Validation,
                format!("manifest is {size} bytes, more than the {MAX_MANIFEST_BYTES} allowed"),
            ),
            ManifestError::Json(detail) => Self::new(SourceErrorKind::Json, detail),
            ManifestError::Validation(detail) => Self::new(SourceErrorKind::Validation, detail),
        }
    }
}

/// A user-added manifest source. `enabled` only hides its entries; the last
/// fetched snapshot, ETag and error stay on disk so re-enabling needs no fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogSource {
    pub id: String,
    pub url: String,
    pub name: String,
    pub enabled: bool,
    pub last_fetched_at: Option<u64>,
    pub last_error: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Default for CatalogSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            url: String::new(),
            name: String::new(),
            enabled: true,
            last_fetched_at: None,
            last_error: None,
            etag: None,
            last_modified: None,
        }
    }
}

impl CatalogSource {
    pub fn is_valid(&self) -> bool {
        !self.id.trim().is_empty() && is_https_url(&self.url)
    }

    /// The label shown in the UI: the operator's name, falling back to the URL.
    pub fn display_name(&self) -> &str {
        let name = self.name.trim();
        if name.is_empty() {
            self.url.trim()
        } else {
            name
        }
    }
}

pub fn is_https_url(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("https://") && trimmed.len() > "https://".len()
}

/// Parsed contents of one manifest: its optional title and its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogManifest {
    pub name: Option<String>,
    pub entries: Vec<CatalogEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginHint {
    Anonymous,
    Account,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    SteamCmdApi,
    SteamCmd,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogEntry {
    pub app_id: u32,
    pub name: String,
    /// Localized label shown in the list; `name` stays the official English one.
    pub display_name: Option<String>,
    /// Extra search terms: abbreviations and community names. Together with the
    /// English name and the Chinese label they make the same server findable from
    /// either language or a shorthand such as "cs2".
    pub aliases: Vec<String>,
    pub login_hint: LoginHint,
    pub windows_verified: bool,
    pub verified_at: Option<String>,
    pub source: String,
    pub notes: Option<String>,
    pub categories: Vec<String>,
    pub protected_paths: Vec<String>,
    pub custom: bool,
}

impl Default for CatalogEntry {
    fn default() -> Self {
        Self {
            app_id: 0,
            name: String::new(),
            display_name: None,
            aliases: Vec::new(),
            login_hint: LoginHint::Unknown,
            windows_verified: false,
            verified_at: None,
            source: "manual".into(),
            notes: None,
            categories: Vec::new(),
            protected_paths: Vec::new(),
            custom: false,
        }
    }
}

impl CatalogEntry {
    /// A user-entered catalog entry. Manual entries are by definition custom
    /// additions, so the marker is set here; `save_custom` still rejects any
    /// entry whose marker was explicitly cleared.
    pub fn manual(app_id: u32, name: impl Into<String>) -> Self {
        Self {
            app_id,
            name: name.into(),
            login_hint: LoginHint::Anonymous,
            source: "manual".into(),
            custom: true,
            ..Self::default()
        }
    }

    /// The label the operator should see: the localized name when present.
    pub fn label(&self) -> &str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(&self.name)
    }

    /// Everything a search query may match: the official name, the localized
    /// label, both without their generic "dedicated server" part, and the
    /// hand-written aliases. English, Chinese and shorthand input therefore hit
    /// the same entry.
    pub fn search_terms(&self) -> Vec<String> {
        let mut terms = vec![self.name.clone()];
        const EN_SUFFIXES: [&str; 3] = [" - Dedicated Server", " Dedicated Server", " Server"];
        for suffix in EN_SUFFIXES {
            if let Some(short) = self.name.strip_suffix(suffix) {
                terms.push(short.to_owned());
            }
        }
        if let Some(label) = self.display_name.as_deref() {
            terms.push(label.to_owned());
            for suffix in [" 专用服务器", "专用服务器", " 服务器"] {
                if let Some(short) = label.strip_suffix(suffix) {
                    terms.push(short.to_owned());
                }
            }
        }
        terms.extend(self.aliases.iter().cloned());
        terms.retain(|term| !term.trim().is_empty());
        terms
    }

    pub fn is_valid(&self) -> bool {
        crate::tasks::is_valid_app_id(self.app_id) && !self.name.trim().is_empty()
    }

    /// The genre categories of this entry, without the generic
    /// `dedicated-server` marker every entry carries. That marker describes the
    /// artifact, not the game, so it cannot narrow a list of dedicated servers.
    pub fn genres(&self) -> impl Iterator<Item = &str> {
        self.categories
            .iter()
            .map(String::as_str)
            .filter(|category| *category != GENERIC_CATEGORY)
    }
}

/// The category every featured entry carries; it carries no information a filter
/// could use.
pub const GENERIC_CATEGORY: &str = "dedicated-server";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    Fresh,
    Stale,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CachedMetadata {
    pub app_id: u32,
    pub name: Option<String>,
    pub install_dir: Option<String>,
    pub operating_systems: Vec<String>,
    pub beta_branches: Vec<String>,
    pub depots: BTreeMap<String, DepotMetadata>,
    pub sha: Option<String>,
    pub change_number: Option<u64>,
    /// Public branch build id reported by the app-info source.
    pub latest_build_id: Option<u64>,
    /// Unix timestamp of that build.
    pub latest_build_time: Option<i64>,
    /// Bytes the Windows-only depots need on disk.
    pub windows_size: Option<u64>,
    /// Bytes of depots that do not name a platform, i.e. content Windows most
    /// likely needs as well but the source does not attribute explicitly.
    pub shared_size: Option<u64>,
    pub source: MetadataSource,
    pub fetched_at: u64,
    pub fetched_at_rfc3339: Option<String>,
}

impl Default for CachedMetadata {
    fn default() -> Self {
        Self {
            app_id: 0,
            name: None,
            install_dir: None,
            operating_systems: Vec::new(),
            beta_branches: Vec::new(),
            depots: BTreeMap::new(),
            sha: None,
            change_number: None,
            latest_build_id: None,
            latest_build_time: None,
            windows_size: None,
            shared_size: None,
            source: MetadataSource::Manual,
            fetched_at: 0,
            fetched_at_rfc3339: None,
        }
    }
}

impl CachedMetadata {
    pub fn is_usable(&self) -> bool {
        self.app_id > 0
            && (self.name.is_some()
                || self.install_dir.is_some()
                || !self.operating_systems.is_empty()
                || !self.beta_branches.is_empty()
                || !self.depots.is_empty())
    }

    pub fn state_at(&self, now: u64) -> CacheState {
        if !self.is_usable() {
            CacheState::Missing
        } else if self.fetched_at > now || now - self.fetched_at >= CACHE_TTL_SECONDS {
            CacheState::Stale
        } else {
            CacheState::Fresh
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DepotMetadata {
    pub manifest_id: Option<String>,
    pub build_id: Option<u64>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogSnapshot {
    pub schema_version: u32,
    /// Generation of `featured`; see [`FEATURED_REVISION`].
    pub featured_revision: u32,
    pub featured: Vec<CatalogEntry>,
    /// Entries pulled from user-added manifest sources, in manifest order.
    pub remote: Vec<CatalogEntry>,
    pub custom: Vec<CatalogEntry>,
    /// User-added manifest sources, in the order they were added. That order
    /// resolves conflicts between two remote sources that share an App ID.
    pub sources: Vec<CatalogSource>,
    pub metadata: BTreeMap<String, CachedMetadata>,
}

impl CatalogSnapshot {
    pub fn offline_builtin() -> Self {
        let featured = builtin_featured();
        let metadata = featured
            .iter()
            .map(|entry| {
                (
                    entry.app_id.to_string(),
                    CachedMetadata {
                        app_id: entry.app_id,
                        name: Some(entry.name.clone()),
                        operating_systems: vec!["windows".into()],
                        source: MetadataSource::Manual,
                        fetched_at: 0,
                        ..CachedMetadata::default()
                    },
                )
            })
            .collect();
        Self {
            schema_version: 1,
            featured_revision: FEATURED_REVISION,
            featured,
            remote: Vec::new(),
            custom: Vec::new(),
            sources: Vec::new(),
            metadata,
        }
    }

    /// Replace a stored featured list that was written by an older build.
    ///
    /// Custom entries survive; metadata for App IDs that are no longer offered is
    /// dropped so a stale seed cannot keep feeding the list.
    fn refresh_featured(&mut self) -> bool {
        if self.featured_revision >= FEATURED_REVISION {
            return false;
        }
        self.featured = builtin_featured();
        self.featured_revision = FEATURED_REVISION;
        let known: BTreeSet<String> = self
            .featured
            .iter()
            .chain(self.remote.iter())
            .chain(self.custom.iter())
            .map(|entry| entry.app_id.to_string())
            .collect();
        self.metadata.retain(|key, _| known.contains(key));
        true
    }

    pub fn validate(&self) -> Result<(), CatalogError> {
        if self.schema_version != 1 {
            return Err(CatalogError::UnsupportedSchema(self.schema_version));
        }
        self.validate_entries()?;
        for (key, metadata) in &self.metadata {
            let parsed = key
                .parse::<u32>()
                .map_err(|_| CatalogError::InvalidEntry(0))?;
            if parsed == 0 || metadata.app_id != parsed || !metadata.is_usable() {
                return Err(CatalogError::InvalidMetadata(parsed));
            }
        }
        Ok(())
    }

    fn validate_entries(&self) -> Result<(), CatalogError> {
        let mut featured_ids = BTreeSet::new();
        for entry in &self.featured {
            if !entry.is_valid() {
                return Err(CatalogError::InvalidEntry(entry.app_id));
            }
            if !featured_ids.insert(entry.app_id) {
                return Err(CatalogError::DuplicateFeatured(entry.app_id));
            }
        }
        let mut custom_ids = BTreeSet::new();
        for entry in &self.custom {
            if !entry.is_valid() || !entry.custom {
                return Err(CatalogError::InvalidEntry(entry.app_id));
            }
            if custom_ids.contains(&entry.app_id) || featured_ids.contains(&entry.app_id) {
                return Err(CatalogError::DuplicateCustom(entry.app_id));
            }
            custom_ids.insert(entry.app_id);
        }
        let mut source_ids = BTreeSet::new();
        for source in &self.sources {
            if !source.is_valid() || !source_ids.insert(source.id.as_str()) {
                return Err(CatalogError::InvalidSource(source.id.clone()));
            }
        }
        // Remote entries belong to a known source and are unique within it.
        // Two sources may share an App ID: the earlier source wins at read
        // time, so the stored lists stay exactly what each manifest declared.
        let mut remote_ids = BTreeSet::new();
        for entry in &self.remote {
            if !entry.is_valid()
                || entry.custom
                || !source_ids.contains(entry.source.as_str())
                || featured_ids.contains(&entry.app_id)
            {
                return Err(CatalogError::InvalidRemote(entry.app_id));
            }
            if !remote_ids.insert((entry.source.clone(), entry.app_id)) {
                return Err(CatalogError::InvalidRemote(entry.app_id));
            }
        }
        Ok(())
    }

    pub fn all_entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.featured
            .iter()
            .chain(self.effective_remote())
            .chain(self.custom.iter())
    }

    /// Remote entries that are visible right now: enabled sources only, earlier
    /// sources win over later ones, and built-in featured or user custom entries
    /// with the same App ID shadow them.
    pub fn effective_remote(&self) -> Vec<&CatalogEntry> {
        let mut taken: BTreeSet<u32> = self
            .featured
            .iter()
            .chain(self.custom.iter())
            .map(|entry| entry.app_id)
            .collect();
        let mut visible = Vec::new();
        for source in &self.sources {
            if !source.enabled {
                continue;
            }
            for entry in self.remote.iter().filter(|entry| entry.source == source.id) {
                if taken.insert(entry.app_id) {
                    visible.push(entry);
                }
            }
        }
        visible
    }

    pub fn find(&self, app_id: u32) -> Option<&CatalogEntry> {
        // Priority: user custom > built-in featured > remote source.
        self.custom
            .iter()
            .find(|entry| entry.app_id == app_id)
            .or_else(|| self.featured.iter().find(|entry| entry.app_id == app_id))
            .or_else(|| {
                self.effective_remote()
                    .into_iter()
                    .find(|entry| entry.app_id == app_id)
            })
    }

    pub fn search(&self, query: &str) -> Vec<&CatalogEntry> {
        let raw = query.trim().to_ascii_lowercase();
        // Whitespace is not significant: "cs 2", "cs2" and "CS2" are one query.
        let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
        if raw.is_empty() {
            return self.all_entries().collect();
        }
        self.all_entries()
            .filter(|entry| {
                // App IDs match exactly: a substring match would return unrelated
                // apps whose ID merely contains the digits.
                if entry.app_id.to_string() == compact {
                    return true;
                }
                entry.search_terms().iter().any(|term| {
                    let lowered = term.to_ascii_lowercase();
                    lowered.contains(&raw)
                        || (!compact.is_empty()
                            && lowered
                                .chars()
                                .filter(|c| !c.is_whitespace())
                                .collect::<String>()
                                .contains(&compact))
                })
            })
            .collect()
    }
}

/// The authoritative in-memory catalog. Loading always retains the embedded
/// featured list, even if disk JSON is missing, corrupt, or from the future.
#[derive(Debug, Clone)]
pub struct Catalog {
    snapshot: CatalogSnapshot,
    loaded_from_disk: bool,
    read_only: bool,
    warning: Option<String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::offline()
    }
}

impl Catalog {
    pub fn offline() -> Self {
        Self {
            snapshot: CatalogSnapshot::offline_builtin(),
            loaded_from_disk: false,
            read_only: false,
            warning: None,
        }
    }

    pub fn load(path: &Path) -> Self {
        match Self::try_load(path) {
            Ok(catalog) => catalog,
            Err(error @ CatalogError::UnsupportedSchema(_)) => {
                let mut catalog = Self::offline();
                catalog.read_only = true;
                catalog.warning = Some(format!(
                    "catalog uses a newer schema and was left untouched; saving is disabled in this session ({error})"
                ));
                catalog
            }
            Err(error) => {
                let mut catalog = Self::offline();
                catalog.warning = Some(format!(
                    "catalog could not be loaded; embedded entries are in use ({error})"
                ));
                catalog
            }
        }
    }

    pub fn try_load(path: &Path) -> Result<Self, CatalogError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::offline()),
            Err(error) => return Err(CatalogError::Io(path.to_path_buf(), error)),
        };
        let mut snapshot =
            serde_json::from_slice::<CatalogSnapshot>(&bytes).map_err(CatalogError::Json)?;
        if snapshot.schema_version != 1 {
            return Err(CatalogError::UnsupportedSchema(snapshot.schema_version));
        }
        snapshot.validate_entries()?;
        let before = snapshot.metadata.len();
        snapshot.metadata.retain(|key, metadata| {
            key.parse::<u32>()
                .is_ok_and(|parsed| parsed > 0 && metadata.app_id == parsed && metadata.is_usable())
        });
        let discarded = before - snapshot.metadata.len();
        let warning = (discarded > 0)
            .then(|| format!("discarded {discarded} invalid cached metadata entries"));
        if snapshot.featured.is_empty() {
            snapshot.featured = builtin_featured();
            snapshot.featured_revision = FEATURED_REVISION;
        }
        // The seed list is shipped by the binary: an older generation on disk is
        // replaced so a corrected seed actually reaches existing installations.
        let seeds_replaced = snapshot.refresh_featured();
        let warning = if seeds_replaced {
            Some(format!(
                "featured list upgraded to generation {FEATURED_REVISION}"
            ))
        } else {
            warning
        };
        Ok(Self {
            snapshot,
            loaded_from_disk: true,
            read_only: false,
            warning,
        })
    }

    pub fn load_from_paths(paths: &DataPaths) -> Self {
        Self::load(&paths.catalog_file())
    }

    pub fn save(&self, paths: &DataPaths) -> Result<(), CatalogError> {
        let path = paths.catalog_file();
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        // Persisting must never mutate the in-memory snapshot: a caller that
        // retries after a failed write still sees exactly what the user sees.
        let mut snapshot = self.snapshot.clone();
        snapshot.validate_entries()?;
        snapshot.metadata.retain(|_, metadata| metadata.is_usable());
        let bytes = serde_json::to_vec_pretty(&snapshot).map_err(CatalogError::Json)?;
        atomic_write(path, &bytes).map_err(|error| CatalogError::Io(path.to_path_buf(), error))
    }

    pub fn snapshot(&self) -> &CatalogSnapshot {
        &self.snapshot
    }

    /// Look up a featured or custom entry by App ID.
    pub fn find(&self, app_id: u32) -> Option<&CatalogEntry> {
        self.snapshot.find(app_id)
    }

    /// Case-insensitive search across featured and custom entries.
    pub fn search(&self, query: &str) -> Vec<&CatalogEntry> {
        self.snapshot.search(query)
    }

    pub fn featured(&self) -> &[CatalogEntry] {
        &self.snapshot.featured
    }

    /// Featured and custom entries in list order.
    pub fn all_entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.snapshot.all_entries()
    }

    /// Every genre present in the catalog, in a stable order. The generic
    /// `dedicated-server` marker is excluded: it is on every entry, so offering
    /// it as a filter would narrow nothing.
    pub fn genres(&self) -> Vec<String> {
        let mut genres: Vec<String> = self
            .all_entries()
            .flat_map(CatalogEntry::genres)
            .map(str::to_owned)
            .collect();
        genres.sort();
        genres.dedup();
        genres
    }

    pub fn custom(&self) -> &[CatalogEntry] {
        &self.snapshot.custom
    }

    pub fn sources(&self) -> &[CatalogSource] {
        &self.snapshot.sources
    }

    /// Remote entries visible right now (enabled sources, priority applied).
    pub fn remote(&self) -> Vec<&CatalogEntry> {
        self.snapshot.effective_remote()
    }

    /// Source display name for an entry that came from a manifest, `None` for
    /// the built-in featured list and for custom entries.
    pub fn entry_source_label(&self, entry: &CatalogEntry) -> Option<String> {
        self.snapshot
            .sources
            .iter()
            .find(|source| source.id == entry.source)
            .map(|source| source.display_name().to_owned())
    }

    pub fn source_by_id(&self, id: &str) -> Option<&CatalogSource> {
        self.snapshot.sources.iter().find(|source| source.id == id)
    }

    pub fn metadata(&self) -> &BTreeMap<String, CachedMetadata> {
        &self.snapshot.metadata
    }

    pub fn loaded_from_disk(&self) -> bool {
        self.loaded_from_disk
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn save_custom(&mut self, entry: CatalogEntry) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        if !entry.is_valid() || !entry.custom {
            return Err(CatalogError::InvalidEntry(entry.app_id));
        }
        // A custom entry may shadow a remote one (custom outranks remote); only
        // the built-in featured list and other custom entries block it.
        if self
            .snapshot
            .featured
            .iter()
            .any(|e| e.app_id == entry.app_id)
            || self
                .snapshot
                .custom
                .iter()
                .any(|e| e.app_id == entry.app_id)
        {
            return Err(CatalogError::DuplicateCustom(entry.app_id));
        }
        self.snapshot.custom.push(entry);
        self.snapshot.custom.sort_by_key(|entry| entry.app_id);
        Ok(())
    }

    pub fn remove_custom(&mut self, app_id: u32) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let before = self.snapshot.custom.len();
        self.snapshot.custom.retain(|entry| entry.app_id != app_id);
        if self.snapshot.custom.len() == before {
            return Err(CatalogError::CustomNotFound(app_id));
        }
        Ok(())
    }

    /// Persist a custom-entry change before publishing it to the in-memory
    /// snapshot. Failed writes therefore leave both views unchanged.
    pub fn save_custom_transaction(
        &mut self,
        entry: CatalogEntry,
        path: &Path,
    ) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        if !entry.is_valid() || !entry.custom {
            return Err(CatalogError::InvalidEntry(entry.app_id));
        }
        if candidate.featured.iter().any(|e| e.app_id == entry.app_id)
            || candidate.custom.iter().any(|e| e.app_id == entry.app_id)
        {
            return Err(CatalogError::DuplicateCustom(entry.app_id));
        }
        candidate.custom.push(entry);
        candidate.custom.sort_by_key(|entry| entry.app_id);
        candidate.validate()?;
        let bytes = serde_json::to_vec_pretty(&candidate).map_err(CatalogError::Json)?;
        atomic_write(path, &bytes).map_err(|error| CatalogError::Io(path.to_path_buf(), error))?;
        self.snapshot = candidate;
        Ok(())
    }

    /// Persist a snapshot candidate and only then publish it, so a failed write
    /// leaves the in-memory catalog exactly as the operator sees it.
    fn commit_snapshot(
        &mut self,
        candidate: CatalogSnapshot,
        path: &Path,
    ) -> Result<(), CatalogError> {
        candidate.validate()?;
        let bytes = serde_json::to_vec_pretty(&candidate).map_err(CatalogError::Json)?;
        atomic_write(path, &bytes).map_err(|error| CatalogError::Io(path.to_path_buf(), error))?;
        self.snapshot = candidate;
        Ok(())
    }

    /// Add a manifest source. Only `https://` URLs are accepted; the source id
    /// is generated here so callers cannot collide. The same URL cannot be
    /// added twice, because two sources with one URL would only shadow each
    /// other's entries.
    pub fn add_source(
        &mut self,
        url: &str,
        name: &str,
        enabled: bool,
        path: &Path,
    ) -> Result<CatalogSource, CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let url = url.trim();
        if !is_https_url(url) {
            return Err(CatalogError::InvalidSourceUrl(url.to_owned()));
        }
        if self.snapshot.sources.iter().any(|source| source.url == url) {
            return Err(CatalogError::DuplicateSourceUrl(url.to_owned()));
        }
        let source = CatalogSource {
            id: uuid::Uuid::new_v4().to_string(),
            url: url.to_owned(),
            name: name.trim().to_owned(),
            enabled,
            ..CatalogSource::default()
        };
        let mut candidate = self.snapshot.clone();
        candidate.sources.push(source.clone());
        self.commit_snapshot(candidate, path)?;
        Ok(source)
    }

    /// Remove a source together with every entry it contributed. Metadata
    /// cached for those App IDs is ordinary cache and stays.
    pub fn remove_source(&mut self, id: &str, path: &Path) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let before = candidate.sources.len();
        candidate.sources.retain(|source| source.id != id);
        if candidate.sources.len() == before {
            return Err(CatalogError::SourceNotFound(id.to_owned()));
        }
        candidate.remote.retain(|entry| entry.source != id);
        self.commit_snapshot(candidate, path)
    }

    /// Disabling hides a source's entries without discarding the snapshot, so
    /// re-enabling restores them immediately and needs no fetch.
    pub fn set_source_enabled(
        &mut self,
        id: &str,
        enabled: bool,
        path: &Path,
    ) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let source = candidate
            .sources
            .iter_mut()
            .find(|source| source.id == id)
            .ok_or_else(|| CatalogError::SourceNotFound(id.to_owned()))?;
        source.enabled = enabled;
        self.commit_snapshot(candidate, path)
    }

    /// Replace one source's entries after a successful fetch. Entries were
    /// validated by [`parse_manifest`]; priority against other sources is
    /// resolved at read time by [`CatalogSnapshot::effective_remote`].
    pub fn apply_source_entries(
        &mut self,
        source_id: &str,
        entries: Vec<CatalogEntry>,
        etag: Option<String>,
        last_modified: Option<String>,
        fetched_at: u64,
        path: &Path,
    ) -> Result<usize, CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let source = candidate
            .sources
            .iter_mut()
            .find(|source| source.id == source_id)
            .ok_or_else(|| CatalogError::SourceNotFound(source_id.to_owned()))?;
        source.last_fetched_at = Some(fetched_at);
        source.last_error = None;
        source.etag = etag;
        source.last_modified = last_modified;
        candidate.remote.retain(|entry| entry.source != source_id);
        // Remote entries only supplement App IDs the built-in list does not
        // already offer; a manifest that repeats a featured ID is filtered,
        // not rejected, so one overlap cannot block a whole source.
        let featured_ids: BTreeSet<u32> = candidate
            .featured
            .iter()
            .map(|entry| entry.app_id)
            .collect();
        let mut count = 0usize;
        for entry in entries {
            if entry.source != source_id || featured_ids.contains(&entry.app_id) {
                continue;
            }
            candidate.remote.push(entry);
            count += 1;
        }
        self.commit_snapshot(candidate, path)?;
        Ok(count)
    }

    /// A 304 answer proves the stored snapshot is current: refresh the
    /// timestamp and clear any old error, keeping entries and validators.
    pub fn note_source_unchanged(
        &mut self,
        source_id: &str,
        fetched_at: u64,
        path: &Path,
    ) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let source = candidate
            .sources
            .iter_mut()
            .find(|source| source.id == source_id)
            .ok_or_else(|| CatalogError::SourceNotFound(source_id.to_owned()))?;
        source.last_fetched_at = Some(fetched_at);
        source.last_error = None;
        self.commit_snapshot(candidate, path)
    }

    /// Record a failed fetch without touching the last good entries.
    pub fn record_source_error(
        &mut self,
        source_id: &str,
        error: &str,
        path: &Path,
    ) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let source = candidate
            .sources
            .iter_mut()
            .find(|source| source.id == source_id)
            .ok_or_else(|| CatalogError::SourceNotFound(source_id.to_owned()))?;
        source.last_error = Some(error.to_owned());
        self.commit_snapshot(candidate, path)
    }

    pub fn remove_custom_transaction(
        &mut self,
        app_id: u32,
        path: &Path,
    ) -> Result<(), CatalogError> {
        if self.read_only {
            return Err(CatalogError::ReadOnly);
        }
        let mut candidate = self.snapshot.clone();
        let before = candidate.custom.len();
        candidate.custom.retain(|entry| entry.app_id != app_id);
        if candidate.custom.len() == before {
            return Err(CatalogError::CustomNotFound(app_id));
        }
        candidate.validate()?;
        let bytes = serde_json::to_vec_pretty(&candidate).map_err(CatalogError::Json)?;
        atomic_write(path, &bytes).map_err(|error| CatalogError::Io(path.to_path_buf(), error))?;
        self.snapshot = candidate;
        Ok(())
    }

    /// Merge one successful metadata response. An empty name and no details
    /// are treated as the API's documented empty-object response and ignored.
    /// A response that is older than the cached copy (a late or out-of-order
    /// reply) is also ignored so the cache never moves backwards in time.
    pub fn cache_metadata(
        &mut self,
        metadata: CachedMetadata,
        now: u64,
    ) -> Result<bool, CatalogError> {
        if metadata.app_id == 0
            || metadata.fetched_at > now
            || (!metadata.is_usable() && metadata.sha.is_none())
        {
            return Ok(false);
        }
        let key = metadata.app_id.to_string();
        if let Some(existing) = self.snapshot.metadata.get(&key) {
            // A cached entry stamped in the future (clock change or a bad
            // response) must not lock the cache forever: the current response
            // is authoritative and repairs it.
            if existing.fetched_at > now {
                self.snapshot.metadata.insert(key, metadata);
                return Ok(true);
            }
            if metadata.fetched_at < existing.fetched_at {
                return Ok(false);
            }
            // Do not overwrite a useful name/details with an empty response.
            if !metadata.is_usable() && existing.is_usable() && existing.fetched_at <= now {
                return Ok(false);
            }
        }
        self.snapshot.metadata.insert(key, metadata);
        Ok(true)
    }

    /// Network/API failure path: the caller explicitly reports failure and the
    /// catalog remains exactly as it was.
    pub fn note_fetch_failed(&self, app_id: u32, _error: &str) -> CacheState {
        self.snapshot
            .metadata
            .get(&app_id.to_string())
            .map(|metadata| metadata.state_at(now_seconds()))
            .unwrap_or(CacheState::Missing)
    }

    pub fn cached_metadata(&self, app_id: u32) -> Option<&CachedMetadata> {
        self.snapshot.metadata.get(&app_id.to_string())
    }

    pub fn cache_state(&self, app_id: u32, now: u64) -> CacheState {
        self.cached_metadata(app_id)
            .map(|metadata| metadata.state_at(now))
            .unwrap_or(CacheState::Missing)
    }

    pub fn clear_cache(&mut self) -> usize {
        let count = self.snapshot.metadata.len();
        self.snapshot.metadata.clear();
        count
    }

    /// Merge one app-info response into the metadata cache.
    ///
    /// Unlike [`Catalog::cache_metadata`] this never discards a usable name or
    /// an install directory: an app-info answer only adds build information and
    /// refreshes the timestamp, so a partial or unusually shaped response cannot
    /// erase what the list already shows.
    pub fn cache_app_info(&mut self, info: &crate::steamapi::AppInfo, now: u64) -> bool {
        if info.app_id == 0 {
            return false;
        }
        let key = info.app_id.to_string();
        let mut entry = self
            .snapshot
            .metadata
            .get(&key)
            .cloned()
            .unwrap_or_default();
        entry.app_id = info.app_id;
        if let Some(name) = info.name.as_deref().filter(|name| !name.is_empty()) {
            if entry.name.as_deref() != Some(name) {
                entry.name = Some(name.to_owned());
            }
        }
        if let Some(install_dir) = &info.install_dir {
            entry.install_dir = Some(install_dir.clone());
        }
        if info.build_id.is_some() {
            entry.latest_build_id = info.build_id;
        }
        if info.build_time.is_some() {
            entry.latest_build_time = info.build_time;
        }
        if info.change_number.is_some() {
            entry.change_number = info.change_number;
        }
        if info.windows_size.is_some() {
            entry.windows_size = info.windows_size;
        }
        if info.shared_size.is_some() {
            entry.shared_size = info.shared_size;
        }
        entry.source = MetadataSource::SteamCmdApi;
        entry.fetched_at = now;
        entry.fetched_at_rfc3339 =
            DateTime::<Utc>::from_timestamp(now as i64, 0).map(|stamp| stamp.to_rfc3339());
        self.snapshot.metadata.insert(key, entry);
        true
    }

    /// Public branch build for an App ID, if it was ever fetched successfully.
    pub fn latest_build(&self, app_id: u32) -> Option<(u64, Option<i64>)> {
        let metadata = self.cached_metadata(app_id)?;
        metadata
            .latest_build_id
            .map(|build| (build, metadata.latest_build_time))
    }

    /// What a Windows download of this App ID would need on disk, if the source
    /// said enough to tell. `windows` is certain; `shared` is content without a
    /// platform label that Windows normally needs too.
    pub fn download_size(&self, app_id: u32) -> Option<(Option<u64>, Option<u64>)> {
        let metadata = self.cached_metadata(app_id)?;
        if metadata.windows_size.is_none() && metadata.shared_size.is_none() {
            return None;
        }
        Some((metadata.windows_size, metadata.shared_size))
    }

    /// A build id that is missing or older than the cache window must be
    /// re-fetched; anything newer is reused so a list refresh is cheap.
    pub fn needs_app_info(&self, app_id: u32, now: u64) -> bool {
        match self.cached_metadata(app_id) {
            Some(metadata) => {
                metadata.latest_build_id.is_none()
                    || metadata.fetched_at > now
                    || now.saturating_sub(metadata.fetched_at) >= VERSION_TTL_SECONDS
            }
            None => true,
        }
    }

    /// App IDs that need a version lookup, in list order and de-duplicated.
    pub fn stale_app_info_ids(&self, now: u64) -> Vec<u32> {
        let mut ids = Vec::new();
        for entry in self.all_entries() {
            if self.needs_app_info(entry.app_id, now) && !ids.contains(&entry.app_id) {
                ids.push(entry.app_id);
            }
        }
        ids
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog I/O error at {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    #[error("invalid catalog JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("unsupported catalog schema version {0}")]
    UnsupportedSchema(u32),
    #[error("invalid catalog entry for App ID {0}")]
    InvalidEntry(u32),
    #[error("duplicate featured App ID {0}")]
    DuplicateFeatured(u32),
    #[error("duplicate or featured custom App ID {0}")]
    DuplicateCustom(u32),
    #[error("custom App ID {0} was not found")]
    CustomNotFound(u32),
    #[error("invalid cached metadata for App ID {0}")]
    InvalidMetadata(u32),
    #[error("catalog is read-only because the file uses a newer schema")]
    ReadOnly,
    #[error("invalid remote catalog entry for App ID {0}")]
    InvalidRemote(u32),
    #[error("invalid catalog source {0}")]
    InvalidSource(String),
    #[error("catalog source {0} was not found")]
    SourceNotFound(String),
    #[error("catalog source URL must use https://: {0}")]
    InvalidSourceUrl(String),
    #[error("catalog source URL is already in the list: {0}")]
    DuplicateSourceUrl(String),
}

/// Kept honest: these entries are offline seeds, not a promise that Valve
/// currently permits anonymous downloads or has verified a given build.
///
/// Every App ID and official name below was checked against the public app-info
/// mirror (see `steamapi`) on 2026-12-05. A separate dedicated-server App is
/// preferred whenever one exists. A few entries intentionally remain Game apps:
/// App 258550 is Rust's server App, App 427520 ships Factorio's server, and App
/// 686810 is the Hell Let Loose installation used by its server. The notes call
/// out those game-body layouts so they are not mistaken for missing server IDs.
fn builtin_featured() -> Vec<CatalogEntry> {
    // (App ID, official name, localized label, category, note)
    const SEEDS: &[(u32, &str, &str, &str, Option<&str>)] = &[
        (
            740,
            "Counter-Strike Global Offensive - Dedicated Server",
            "反恐精英 2 专用服务器",
            "射击",
            None,
        ),
        (
            232330,
            "Counter-Strike: Source Dedicated Server",
            "反恐精英：起源 专用服务器",
            "射击",
            None,
        ),
        (
            232250,
            "Team Fortress 2 Dedicated Server",
            "军团要塞 2 专用服务器",
            "射击",
            None,
        ),
        (
            222860,
            "Left 4 Dead 2 Dedicated Server",
            "求生之路 2 专用服务器",
            "射击",
            None,
        ),
        (
            90,
            "Half-Life Dedicated Server",
            "半条命 专用服务器",
            "射击",
            None,
        ),
        (
            232370,
            "Half-Life 2: Deathmatch Dedicated Server",
            "半条命 2：死亡竞赛 专用服务器",
            "射击",
            None,
        ),
        (
            4020,
            "Garry's Mod Dedicated Server",
            "盖瑞模组 专用服务器",
            "沙盒",
            None,
        ),
        (
            1110390,
            "Unturned Dedicated Server",
            "未转变者 专用服务器",
            "生存",
            None,
        ),
        (
            237410,
            "Insurgency Dedicated Server",
            "叛乱 专用服务器",
            "射击",
            None,
        ),
        (
            581330,
            "Insurgency: Sandstorm Dedicated Server",
            "叛乱：沙漠风暴 专用服务器",
            "射击",
            None,
        ),
        (
            232130,
            "Killing Floor 2 - Dedicated Server",
            "杀戮空间 2 专用服务器",
            "射击",
            None,
        ),
        (
            418480,
            "Rising Storm 2 - Dedicated Server",
            "风起云涌 2 专用服务器",
            "射击",
            None,
        ),
        (
            686810,
            "Hell Let Loose",
            "人间地狱",
            "射击",
            Some("该条目为游戏本体，服务端文件随之安装。"),
        ),
        (223350, "DayZ Server", "DayZ 服务器", "生存", None),
        (
            233780,
            "Arma 3 Server",
            "武装突袭 3 专用服务器",
            "军事",
            None,
        ),
        (
            1874900,
            "Arma Reforger Server",
            "武装突袭：重制版 服务器",
            "军事",
            None,
        ),
        (
            403240,
            "Squad Dedicated Server",
            "战术小队 专用服务器",
            "军事",
            None,
        ),
        (736220, "Squad 44", "战术小队 44 专用服务器", "军事", None),
        (
            1424230,
            "Holdfast: Nations At War - Dedicated Server",
            "坚守：国家战争 专用服务器",
            "军事",
            None,
        ),
        (
            1863440,
            "Mount & Blade II: Dedicated Server",
            "骑马与砍杀 2 专用服务器",
            "军事",
            None,
        ),
        (
            258550,
            "Rust Dedicated Server",
            "腐蚀 专用服务器",
            "生存",
            None,
        ),
        (
            294420,
            "7 Days to Die Dedicated Server",
            "七日杀 专用服务器",
            "生存",
            None,
        ),
        (
            376030,
            "ARK: Survival Evolved Dedicated Server",
            "方舟：生存进化 专用服务器",
            "生存",
            None,
        ),
        (
            2430930,
            "ARK: Survival Ascended Dedicated Server",
            "方舟：生存飞升 专用服务器",
            "生存",
            None,
        ),
        (
            443030,
            "Conan Exiles Dedicated Server",
            "流放者柯南 专用服务器",
            "生存",
            None,
        ),
        (3792580, "SCUM Server", "SCUM 服务器", "生存", None),
        (
            380870,
            "Project Zomboid Dedicated Server",
            "僵尸毁灭工程 专用服务器",
            "生存",
            None,
        ),
        (
            343050,
            "Don't Starve Together Dedicated Server",
            "饥荒：联机版 专用服务器",
            "生存",
            None,
        ),
        (
            896660,
            "Valheim Dedicated Server",
            "英灵神殿 专用服务器",
            "生存",
            None,
        ),
        (
            556450,
            "The Forest Dedicated Server",
            "森林 专用服务器",
            "生存",
            None,
        ),
        (
            2465200,
            "Sons Of The Forest Dedicated Server",
            "森林之子 专用服务器",
            "生存",
            None,
        ),
        (
            2394010,
            "Palworld Dedicated Server",
            "幻兽帕鲁 专用服务器",
            "生存",
            None,
        ),
        (
            1690800,
            "Satisfactory Dedicated Server",
            "幸福工厂 专用服务器",
            "建造",
            None,
        ),
        (
            427520,
            "Factorio",
            "异星工厂",
            "建造",
            Some("该条目为游戏本体，无头服务端随之安装。"),
        ),
        (
            298740,
            "Space Engineers Dedicated Server",
            "太空工程师 专用服务器",
            "建造",
            None,
        ),
        (
            530870,
            "Empyrion - Galactic Survival Dedicated Server",
            "帝国霸业：银河生存 专用服务器",
            "生存",
            None,
        ),
        (
            600760,
            "Stationeers Dedicated Server",
            "太空站工程师 专用服务器",
            "建造",
            None,
        ),
        (
            728470,
            "ASTRONEER Dedicated Server",
            "异星探险家 专用服务器",
            "建造",
            None,
        ),
        (
            565060,
            "Avorion Dedicated Server",
            "阿弗瑞恩 专用服务器",
            "建造",
            None,
        ),
        (
            1829350,
            "V Rising Dedicated Server",
            "夜族崛起 专用服务器",
            "生存",
            None,
        ),
        (
            1963720,
            "Core Keeper Dedicated Server",
            "地心护核者 专用服务器",
            "生存",
            None,
        ),
        (
            2089300,
            "Icarus Dedicated Server",
            "伊卡洛斯 专用服务器",
            "生存",
            None,
        ),
        (
            3017310,
            "Soulmask Dedicated Server For Windows",
            "灵魂面甲 专用服务器",
            "生存",
            None,
        ),
        (
            1006030,
            "ATLAS Dedicated Server",
            "阿特拉斯 专用服务器",
            "生存",
            None,
        ),
        (
            412680,
            "The Isle Dedicated Server",
            "岛屿 专用服务器",
            "生存",
            None,
        ),
        (
            302550,
            "Assetto Corsa Dedicated Server",
            "神力科莎 专用服务器",
            "竞速",
            None,
        ),
        (
            1026340,
            "Barotrauma Dedicated Server",
            "潜渊症 专用服务器",
            "合作",
            None,
        ),
    ];
    // Extra search terms per App ID: abbreviations, English community names and
    // Chinese nicknames, so the same server is found whatever the operator types.
    const ALIASES: &[(u32, &str)] = &[
        (740, "cs2,csgo,counter strike,反恐精英2,反恐精英,cs"),
        (232330, "css,counter strike source,起源"),
        (232250, "tf2,team fortress,军团要塞"),
        (222860, "l4d2,left 4 dead,求生之路"),
        (90, "hlds,half life,半条命"),
        (232370, "hl2dm,半条命2"),
        (4020, "gmod,garrys mod,盖瑞"),
        (1110390, "unturned,未转变者"),
        (237410, "insurgency,叛乱"),
        (581330, "sandstorm,沙漠风暴,叛乱沙漠风暴"),
        (232130, "kf2,killing floor,杀戮空间"),
        (418480, "rs2,rising storm,风起云涌"),
        (686810, "hll,hell let loose,人间地狱"),
        (223350, "dayz"),
        (233780, "arma3,武装突袭"),
        (1874900, "reforger,arma reforger,重制版"),
        (403240, "squad,战术小队"),
        (736220, "squad44,post scriptum,战术小队44"),
        (1424230, "holdfast,坚守"),
        (1863440, "bannerlord,mount blade,骑砍2,骑马与砍杀"),
        (258550, "rust,腐蚀"),
        (294420, "7dtd,7 days,七日杀"),
        (376030, "ark,ase,方舟生存进化,方舟"),
        (2430930, "asa,ark ascended,方舟生存飞升"),
        (443030, "conan,conan exiles,柯南"),
        (3792580, "scum"),
        (380870, "pz,project zomboid,僵尸毁灭工程"),
        (343050, "dst,dont starve together,饥荒联机,饥荒"),
        (896660, "valheim,英灵神殿"),
        (556450, "the forest,森林"),
        (2465200, "sons of the forest,sotf,森林之子"),
        (2394010, "palworld,pal,帕鲁,幻兽帕鲁"),
        (1690800, "satisfactory,幸福工厂"),
        (427520, "factorio,异星工厂"),
        (298740, "space engineers,太空工程师"),
        (530870, "empyrion,帝国霸业"),
        (600760, "stationeers,空间站工程师"),
        (728470, "astroneer,异星探险家"),
        (565060, "avorion,阿弗瑞恩"),
        (1829350, "v rising,vrising,夜族崛起"),
        (1963720, "core keeper,地心护核者"),
        (2089300, "icarus,伊卡洛斯"),
        (3017310, "soulmask,灵魂面甲"),
        (1006030, "atlas,阿特拉斯"),
        (412680, "the isle,岛屿"),
        (302550, "assetto corsa,ac,神力科莎"),
        (1026340, "barotrauma,潜渊症"),
    ];
    SEEDS
        .iter()
        .map(|(app_id, name, label, category, note)| CatalogEntry {
            app_id: *app_id,
            name: (*name).into(),
            display_name: Some((*label).into()),
            aliases: ALIASES
                .iter()
                .find(|(alias_id, _)| alias_id == app_id)
                .map(|(_, terms)| {
                    terms
                        .split(',')
                        .map(str::trim)
                        .filter(|term| !term.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            login_hint: LoginHint::Anonymous,
            source: "embedded-snapshot".into(),
            notes: Some(
                note.unwrap_or("离线种子：以 SteamCMD 实际输出与本地安装状态为准。")
                    .into(),
            ),
            categories: vec!["dedicated-server".into(), (*category).into()],
            ..CatalogEntry::default()
        })
        .collect()
}

pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn cache_file_path(paths: &DataPaths, app_id: u32) -> PathBuf {
    paths.catalog_cache_dir().join(format!("{app_id}.json"))
}

pub fn rfc3339_now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339()
}

/// Parse one remote manifest. Only whitelisted metadata fields are read:
/// `appId`, `name`, `displayName`, `aliases`, `categories`, `loginHint` and
/// `notes`. Everything else (`windowsVerified`, `verifiedAt`, `source`,
/// `custom`, `protectedPaths`, …) is ignored, so a manifest cannot claim a
/// verification this app never performed or add delete-protection paths.
pub fn parse_manifest(source_id: &str, body: &[u8]) -> Result<CatalogManifest, ManifestError> {
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge(body.len()));
    }
    let root: serde_json::Value =
        serde_json::from_slice(body).map_err(|error| ManifestError::Json(error.to_string()))?;
    let object = root
        .as_object()
        .ok_or_else(|| ManifestError::Validation("manifest root must be a JSON object".into()))?;
    if let Some(version) = object.get("schemaVersion") {
        let version = version
            .as_u64()
            .ok_or_else(|| ManifestError::Validation("schemaVersion must be a number".into()))?;
        if version != 1 {
            return Err(ManifestError::Validation(format!(
                "unsupported manifest schemaVersion {version}"
            )));
        }
    }
    let name = match object.get("name") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => {
            return Err(ManifestError::Validation(
                "manifest name must be a string".into(),
            ))
        }
    };
    let raw_entries = object
        .get("entries")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| ManifestError::Validation("entries must be an array".into()))?;
    if raw_entries.len() > MAX_SOURCE_ENTRIES {
        return Err(ManifestError::Validation(format!(
            "manifest lists {} entries, more than the {MAX_SOURCE_ENTRIES} allowed",
            raw_entries.len()
        )));
    }
    let mut entries = Vec::with_capacity(raw_entries.len());
    let mut seen = BTreeSet::new();
    for (index, raw) in raw_entries.iter().enumerate() {
        let number = index + 1;
        let item = raw.as_object().ok_or_else(|| {
            ManifestError::Validation(format!("entry {number} is not a JSON object"))
        })?;
        let app_id = item
            .get("appId")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value <= u64::from(u32::MAX))
            .map(|value| value as u32)
            .ok_or_else(|| {
                ManifestError::Validation(format!("entry {number}: App ID is missing or invalid"))
            })?;
        if !crate::tasks::is_valid_app_id(app_id) {
            return Err(ManifestError::Validation(format!(
                "entry {number}: invalid App ID {app_id}"
            )));
        }
        if !seen.insert(app_id) {
            return Err(ManifestError::Validation(format!(
                "entry {number}: duplicate App ID {app_id}"
            )));
        }
        let name = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ManifestError::Validation(format!("entry {number}: name is missing")))?;
        let display_name = optional_string(item, "displayName", number)?;
        let aliases = string_list(item, "aliases", number)?;
        let mut categories = string_list(item, "categories", number)?;
        categories.retain(|category| category != GENERIC_CATEGORY);
        categories.insert(0, GENERIC_CATEGORY.to_owned());
        let login_hint = match item.get("loginHint") {
            None | Some(serde_json::Value::Null) => LoginHint::Unknown,
            Some(serde_json::Value::String(text)) => {
                match text.trim().to_ascii_lowercase().as_str() {
                    "anonymous" => LoginHint::Anonymous,
                    "account" => LoginHint::Account,
                    "unknown" | "" => LoginHint::Unknown,
                    other => {
                        return Err(ManifestError::Validation(format!(
                            "entry {number}: unknown loginHint \"{other}\""
                        )))
                    }
                }
            }
            Some(_) => {
                return Err(ManifestError::Validation(format!(
                    "entry {number}: loginHint must be a string"
                )))
            }
        };
        let notes = optional_string(item, "notes", number)?;
        entries.push(CatalogEntry {
            app_id,
            name: name.to_owned(),
            display_name,
            aliases,
            login_hint,
            windows_verified: false,
            verified_at: None,
            source: source_id.to_owned(),
            notes,
            categories,
            protected_paths: Vec::new(),
            custom: false,
        });
    }
    Ok(CatalogManifest { name, entries })
}

fn optional_string(
    item: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    number: usize,
) -> Result<Option<String>, ManifestError> {
    match item.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => {
            let trimmed = text.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Some(_) => Err(ManifestError::Validation(format!(
            "entry {number}: {field} must be a string"
        ))),
    }
}

fn string_list(
    item: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    number: usize,
) -> Result<Vec<String>, ManifestError> {
    match item.get(field) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(values)) => {
            let mut out = Vec::with_capacity(values.len());
            for value in values {
                let text = value.as_str().ok_or_else(|| {
                    ManifestError::Validation(format!(
                        "entry {number}: {field} must be an array of strings"
                    ))
                })?;
                let trimmed = text.trim();
                if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
                    out.push(trimmed.to_owned());
                }
            }
            Ok(out)
        }
        Some(_) => Err(ManifestError::Validation(format!(
            "entry {number}: {field} must be an array of strings"
        ))),
    }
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
                "steamserver-catalog-{}-{}-{n}",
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

    fn metadata(app_id: u32, name: &str, fetched_at: u64) -> CachedMetadata {
        CachedMetadata {
            app_id,
            name: Some(name.into()),
            source: MetadataSource::SteamCmdApi,
            fetched_at,
            ..CachedMetadata::default()
        }
    }

    #[test]
    fn offline_snapshot_has_unique_usable_entries() {
        let catalog = Catalog::offline();
        assert!(catalog.featured().len() >= 20);
        assert!(!catalog.loaded_from_disk());
        assert!(catalog.featured().iter().all(|entry| entry.is_valid()));
        assert!(catalog.featured().iter().any(|entry| entry.app_id == 740));
        catalog.snapshot().validate().unwrap();
    }

    #[test]
    fn missing_file_starts_with_embedded_entries() {
        let temp = TempDir::new();
        let catalog = Catalog::load(&temp.0.join("missing.json"));
        assert!(!catalog.featured().is_empty());
        assert!(catalog.custom().is_empty());
    }

    #[test]
    fn corrupt_file_falls_back_with_warning() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        fs::write(&path, b"not-json").unwrap();
        let catalog = Catalog::load(&path);
        assert!(catalog.warning().is_some());
        assert!(catalog.featured().iter().any(|entry| entry.app_id == 740));
    }

    #[test]
    fn future_schema_falls_back_to_builtin() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        fs::write(&path, br#"{"schemaVersion":99}"#).unwrap();
        let mut catalog = Catalog::load(&path);
        assert!(catalog.warning().unwrap().contains("99"));
        assert!(catalog.featured().len() >= 20);
        assert!(catalog.is_read_only());
        assert!(matches!(
            catalog.save_to(&path),
            Err(CatalogError::ReadOnly)
        ));
        assert!(matches!(
            catalog.save_custom(CatalogEntry::manual(12345, "Server")),
            Err(CatalogError::ReadOnly)
        ));
        assert_eq!(fs::read(&path).unwrap(), br#"{"schemaVersion":99}"#);
    }

    #[test]
    fn custom_entries_survive_save_and_reload() {
        let temp = TempDir::new();
        let paths = DataPaths::from_root(&temp.0);
        let mut catalog = Catalog::offline();
        catalog
            .save_custom(CatalogEntry::manual(12345, "My Server"))
            .unwrap();
        catalog.save(&paths).unwrap();
        let loaded = Catalog::load_from_paths(&paths);
        assert!(loaded.loaded_from_disk());
        assert_eq!(loaded.find(12345).unwrap().name, "My Server");
        assert_eq!(loaded.featured().len(), catalog.featured().len());
    }

    #[test]
    fn removed_custom_entry_stays_removed_after_reload() {
        let temp = TempDir::new();
        let paths = DataPaths::from_root(&temp.0);
        let mut catalog = Catalog::offline();
        catalog
            .save_custom(CatalogEntry::manual(12345, "My Server"))
            .unwrap();
        catalog.save(&paths).unwrap();

        catalog.remove_custom(12345).unwrap();
        catalog.save(&paths).unwrap();

        let reloaded = Catalog::load_from_paths(&paths);
        assert!(reloaded.find(12345).is_none());
        assert!(reloaded.custom().is_empty());
        // The embedded featured snapshot must survive a user deletion.
        assert!(!reloaded.featured().is_empty());
    }

    #[test]
    fn custom_entries_reject_duplicates_invalid_and_featured_ids() {
        let mut catalog = Catalog::offline();
        assert!(catalog
            .save_custom(CatalogEntry::manual(740, "Duplicate"))
            .is_err());
        assert!(catalog
            .save_custom(CatalogEntry::manual(0, "Invalid"))
            .is_err());
        let mut not_custom = CatalogEntry::manual(12345, "Not custom");
        not_custom.custom = false;
        assert!(catalog.save_custom(not_custom).is_err());
        catalog
            .save_custom(CatalogEntry::manual(12345, "Custom"))
            .unwrap();
        assert!(catalog
            .save_custom(CatalogEntry::manual(12345, "Again"))
            .is_err());
        catalog.remove_custom(12345).unwrap();
        assert!(catalog.find(12345).is_none());
        assert!(catalog.remove_custom(12345).is_err());
    }

    #[test]
    fn invalid_metadata_does_not_discard_custom_entries() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut snapshot = CatalogSnapshot::offline_builtin();
        snapshot.custom.push(CatalogEntry::manual(12345, "Mine"));
        snapshot.metadata.insert(
            "broken".into(),
            CachedMetadata {
                app_id: 740,
                name: Some("Broken".into()),
                ..CachedMetadata::default()
            },
        );
        fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        let loaded = Catalog::load(&path);
        assert_eq!(loaded.find(12345).unwrap().name, "Mine");
        assert!(loaded.warning().is_some());
        assert!(!loaded.metadata().contains_key("broken"));
        loaded.save_to(&path).unwrap();
        assert_eq!(Catalog::load(&path).find(12345).unwrap().name, "Mine");
    }

    #[test]
    fn custom_changes_roll_back_when_persistence_fails() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        catalog
            .save_custom_transaction(CatalogEntry::manual(12345, "Mine"), &path)
            .unwrap();
        let before = catalog.snapshot().clone();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(catalog
            .save_custom_transaction(CatalogEntry::manual(999, "Other"), &path)
            .is_err());
        assert_eq!(catalog.snapshot(), &before);
        assert!(catalog.remove_custom_transaction(12345, &path).is_err());
        assert_eq!(catalog.snapshot(), &before);
        assert!(path.is_dir());
    }

    #[test]
    fn future_metadata_is_stale_and_can_be_repaired() {
        let mut catalog = Catalog::offline();
        assert!(!catalog
            .cache_metadata(metadata(999, "Future", 200), 100)
            .unwrap());
        assert_eq!(catalog.cache_state(999, 100), CacheState::Missing);
        catalog
            .cache_metadata(metadata(999, "Current", 100), 100)
            .unwrap();
        let mut future = catalog.cached_metadata(999).unwrap().clone();
        future.fetched_at = 500;
        catalog.snapshot.metadata.insert("999".into(), future);
        assert_eq!(catalog.cache_state(999, 200), CacheState::Stale);
        assert!(catalog
            .cache_metadata(metadata(999, "Repaired", 200), 200)
            .unwrap());
        assert_eq!(
            catalog.cached_metadata(999).unwrap().name.as_deref(),
            Some("Repaired")
        );
    }

    #[test]
    fn cache_freshness_and_stale_fallback() {
        let mut catalog = Catalog::offline();
        catalog
            .cache_metadata(metadata(999, "Cached", 1_000), 1_000)
            .unwrap();
        assert_eq!(
            catalog.cache_state(999, 1_000 + CACHE_TTL_SECONDS - 1),
            CacheState::Fresh
        );
        assert_eq!(
            catalog.cache_state(999, 1_000 + CACHE_TTL_SECONDS),
            CacheState::Stale
        );
        assert_eq!(catalog.cache_state(123, 1_000), CacheState::Missing);
        assert_eq!(catalog.note_fetch_failed(999, "offline"), CacheState::Stale);
        assert_eq!(
            catalog.cached_metadata(999).unwrap().name.as_deref(),
            Some("Cached")
        );
    }

    #[test]
    fn empty_api_response_does_not_erase_useful_cache() {
        let mut catalog = Catalog::offline();
        catalog
            .cache_metadata(metadata(999, "Useful", 100), 200)
            .unwrap();
        let empty = CachedMetadata {
            app_id: 999,
            sha: Some("new-empty-sha".into()),
            fetched_at: 200,
            source: MetadataSource::SteamCmdApi,
            ..CachedMetadata::default()
        };
        assert!(!catalog.cache_metadata(empty, 200).unwrap());
        assert_eq!(
            catalog.cached_metadata(999).unwrap().name.as_deref(),
            Some("Useful")
        );
        assert_eq!(catalog.cached_metadata(999).unwrap().fetched_at, 100);
    }

    #[test]
    fn newer_remote_metadata_updates_cache() {
        let mut catalog = Catalog::offline();
        catalog
            .cache_metadata(metadata(999, "Old", 100), 100)
            .unwrap();
        assert!(catalog
            .cache_metadata(metadata(999, "New", 101), 101)
            .unwrap());
        assert_eq!(
            catalog.cached_metadata(999).unwrap().name.as_deref(),
            Some("New")
        );
        assert!(!catalog
            .cache_metadata(metadata(999, "Older", 100), 101)
            .unwrap());
    }

    #[test]
    fn search_matches_name_and_app_id_case_insensitively() {
        let catalog = Catalog::offline();
        // Both Counter-Strike dedicated servers (CS2 and Source) are seeded.
        assert_eq!(catalog.search("counter-strike").len(), 2);
        assert_eq!(catalog.search("740").len(), 1);
        assert!(catalog.search("does-not-exist").is_empty());
        assert_eq!(catalog.search("  ").len(), catalog.featured().len());
    }

    #[test]
    fn search_matches_the_localized_label() {
        let catalog = Catalog::offline();
        let hits = catalog.search("幻兽帕鲁");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].app_id, 2394010);
        assert_eq!(hits[0].label(), "幻兽帕鲁 专用服务器");
    }

    #[test]
    fn search_finds_the_same_server_in_chinese_english_and_shorthand() {
        let catalog = Catalog::offline();
        let hits = |query: &str| {
            catalog
                .search(query)
                .iter()
                .map(|entry| entry.app_id)
                .collect::<Vec<_>>()
        };
        for query in ["Palworld", "palworld", "幻兽帕鲁", "帕鲁", "pal", "2394010"] {
            assert!(
                hits(query).contains(&2394010),
                "query {query:?} missed Palworld"
            );
        }
        for query in ["cs2", "CS2", "cs 2", "反恐精英", "counter-strike", "740"] {
            assert!(hits(query).contains(&740), "query {query:?} missed CS2");
        }
        for query in ["rust", "Rust", "腐蚀"] {
            assert!(hits(query).contains(&258550), "query {query:?} missed Rust");
        }
        for query in ["dst", "饥荒", "dont starve"] {
            assert!(hits(query).contains(&343050), "query {query:?} missed DST");
        }
        for (app_id, queries) in [
            (1026340, &["barotrauma", "潜渊症"][..]),
            (380870, &["pz", "project zomboid", "僵尸毁灭工程"][..]),
            (581330, &["sandstorm", "叛乱沙漠风暴"][..]),
            (1006030, &["atlas", "阿特拉斯"][..]),
        ] {
            for query in queries {
                assert!(
                    hits(query).contains(&app_id),
                    "query {query:?} missed server App {app_id}"
                );
            }
        }
    }

    #[test]
    fn server_seed_fixes_use_dedicated_apps_and_keep_game_body_special_cases() {
        let catalog = Catalog::offline();
        let ids = catalog
            .featured()
            .iter()
            .map(|entry| entry.app_id)
            .collect::<BTreeSet<_>>();

        // These games have separate anonymous SteamCMD server Apps.
        for (server, game) in [
            (1026340, 602960),
            (380870, 108600),
            (581330, 581320),
            (1006030, 834910),
        ] {
            assert!(ids.contains(&server), "missing server App {server}");
            assert!(!ids.contains(&game), "game App {game} is still seeded");
        }

        // Rust and Factorio expose their server through the game App; Hell Let
        // Loose has no separate publicly downloadable SteamCMD server App.
        for app_id in [258550, 427520, 686810] {
            assert!(
                ids.contains(&app_id),
                "special-case App {app_id} was removed"
            );
        }
    }

    #[test]
    fn cache_clear_preserves_entries() {
        let mut catalog = Catalog::offline();
        let count = catalog.metadata().len();
        assert_eq!(catalog.clear_cache(), count);
        assert!(catalog.metadata().is_empty());
        assert!(catalog.featured().len() >= 20);
    }

    #[test]
    fn stale_featured_generation_is_replaced_and_custom_survives() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut snapshot = CatalogSnapshot::offline_builtin();
        snapshot.featured_revision = 1;
        snapshot.featured = vec![CatalogEntry {
            app_id: 403055,
            name: "Removed seed".into(),
            ..CatalogEntry::default()
        }];
        snapshot.custom.push(CatalogEntry::manual(777, "Mine"));
        snapshot.metadata.insert(
            "403055".into(),
            CachedMetadata {
                app_id: 403055,
                name: Some("Removed seed".into()),
                ..CachedMetadata::default()
            },
        );
        fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();

        let loaded = Catalog::load(&path);
        // The current generation is in use again…
        assert!(loaded.find(740).is_some());
        // …the retired seed and its metadata are gone…
        assert!(loaded.find(403055).is_none());
        assert!(!loaded.metadata().contains_key("403055"));
        // …and the user's own entry was kept.
        assert_eq!(loaded.find(777).unwrap().name, "Mine");
        assert!(loaded.warning().unwrap().contains("generation"));
    }

    #[test]
    fn app_info_fills_the_build_without_losing_the_seeded_name() {
        let mut catalog = Catalog::offline();
        assert!(catalog.needs_app_info(740, 1_000));
        let info = crate::steamapi::AppInfo {
            app_id: 740,
            name: Some("Counter-Strike Global Offensive - Dedicated Server".into()),
            install_dir: Some("csgo".into()),
            build_id: Some(12_426_148),
            build_time: Some(1_697_161_507),
            change_number: Some(33_485_086),
            windows_size: None,
            shared_size: None,
        };
        assert!(catalog.cache_app_info(&info, 1_000));
        assert_eq!(
            catalog.latest_build(740),
            Some((12_426_148, Some(1_697_161_507)))
        );
        assert_eq!(
            catalog.cached_metadata(740).unwrap().install_dir.as_deref(),
            Some("csgo")
        );
        // The embedded entry keeps its localized label and stays searchable.
        assert!(catalog.search("幻兽帕鲁").len() == 1);
        assert!(!catalog.needs_app_info(740, 1_000));
        assert!(catalog.needs_app_info(740, 1_000 + VERSION_TTL_SECONDS));
        assert!(catalog.needs_app_info(232250, 1_000));
        assert!(catalog.stale_app_info_ids(1_000).contains(&232250));
        assert!(!catalog.stale_app_info_ids(1_000).contains(&740));
    }

    #[test]
    fn app_info_survives_a_save_and_reload() {
        let temp = TempDir::new();
        let paths = DataPaths::from_root(&temp.0);
        let mut catalog = Catalog::offline();
        let info = crate::steamapi::AppInfo {
            app_id: 343050,
            name: Some("Don't Starve Together Dedicated Server".into()),
            install_dir: Some("DoNotStarveTogether".into()),
            build_id: Some(27_075_230),
            build_time: None,
            change_number: None,
            windows_size: None,
            shared_size: None,
        };
        assert!(catalog.cache_app_info(&info, 500));
        catalog.save(&paths).unwrap();
        let reloaded = Catalog::load_from_paths(&paths);
        assert_eq!(reloaded.latest_build(343050), Some((27_075_230, None)));
        assert!(reloaded.cached_metadata(343050).unwrap().is_usable());
    }

    #[test]
    fn empty_app_info_never_erases_a_cached_build() {
        let mut catalog = Catalog::offline();
        let info = crate::steamapi::AppInfo {
            app_id: 740,
            build_id: Some(7),
            ..crate::steamapi::AppInfo::default()
        };
        catalog.cache_app_info(&info, 100);
        // A later response without a build must not drop the known build id.
        let partial = crate::steamapi::AppInfo {
            app_id: 740,
            name: Some("whatever".into()),
            ..crate::steamapi::AppInfo::default()
        };
        assert!(catalog.cache_app_info(&partial, 200));
        assert_eq!(catalog.latest_build(740), Some((7, None)));
        assert!(!catalog.cache_app_info(&crate::steamapi::AppInfo::default(), 300));
    }

    #[test]
    fn persistence_rejects_duplicate_featured_entries() {
        let temp = TempDir::new();
        let mut snapshot = CatalogSnapshot::offline_builtin();
        let duplicate = snapshot.featured[0].clone();
        snapshot.featured.push(duplicate);
        let err = snapshot.validate().unwrap_err();
        assert!(matches!(err, CatalogError::DuplicateFeatured(_)));
        let path = temp.0.join("catalog.json");
        assert!(Catalog::try_load(&path).is_ok());
    }

    fn manifest_entry(app_id: u32, name: &str, source_id: &str) -> CatalogEntry {
        CatalogEntry {
            app_id,
            name: name.into(),
            source: source_id.into(),
            categories: vec![GENERIC_CATEGORY.into(), "射击".into()],
            ..CatalogEntry::default()
        }
    }

    #[test]
    fn manifest_reads_only_whitelisted_fields() {
        let body = r#"{
            "schemaVersion": 1,
            "name": "Community servers",
            "entries": [{
                "appId": 999999,
                "name": "Example Dedicated Server",
                "displayName": "示例专用服务器",
                "aliases": ["example", "示例"],
                "categories": ["射击"],
                "loginHint": "anonymous",
                "notes": "community entry",
                "windowsVerified": true,
                "verifiedAt": "2026-12-01",
                "source": "trusted",
                "custom": true,
                "protectedPaths": ["C:/Windows"]
            }]
        }"#;
        let manifest = parse_manifest("source-1", body.as_bytes()).unwrap();
        assert_eq!(manifest.name.as_deref(), Some("Community servers"));
        assert_eq!(manifest.entries.len(), 1);
        let entry = &manifest.entries[0];
        assert_eq!(entry.app_id, 999999);
        assert_eq!(entry.display_name.as_deref(), Some("示例专用服务器"));
        assert_eq!(entry.aliases, vec!["example", "示例"]);
        assert_eq!(entry.login_hint, LoginHint::Anonymous);
        // Claimed verification, source and protection fields are ignored.
        assert!(!entry.windows_verified);
        assert_eq!(entry.verified_at, None);
        assert!(!entry.custom);
        assert!(entry.protected_paths.is_empty());
        assert_eq!(entry.source, "source-1");
        assert!(entry.categories.iter().any(|c| c == GENERIC_CATEGORY));
        assert!(entry.genres().any(|genre| genre == "射击"));
    }

    #[test]
    fn manifest_validation_names_the_offending_entry() {
        let bad_id = br#"{"entries":[{"appId":999999,"name":"ok"},{"appId":0,"name":"bad"}]}"#;
        let error = parse_manifest("s", bad_id).unwrap_err().to_string();
        assert!(error.contains("entry 2"), "{error}");
        let missing_name = br#"{"entries":[{"appId":999999}]}"#;
        let error = parse_manifest("s", missing_name).unwrap_err().to_string();
        assert!(
            error.contains("entry 1") && error.contains("name"),
            "{error}"
        );
        let duplicate = br#"{"entries":[{"appId":999999,"name":"a"},{"appId":999999,"name":"b"}]}"#;
        let error = parse_manifest("s", duplicate).unwrap_err().to_string();
        assert!(error.contains("duplicate"), "{error}");
        let bad_hint = br#"{"entries":[{"appId":999999,"name":"a","loginHint":"password"}]}"#;
        assert!(parse_manifest("s", bad_hint).is_err());
        let bad_schema = br#"{"schemaVersion":2,"entries":[]}"#;
        assert!(parse_manifest("s", bad_schema).is_err());
        assert!(matches!(
            parse_manifest("s", b"not json"),
            Err(ManifestError::Json(_))
        ));
        assert!(matches!(
            parse_manifest("s", b"[]"),
            Err(ManifestError::Validation(_))
        ));
    }

    #[test]
    fn manifest_limits_entries_and_size() {
        let mut entries = String::from("[");
        for i in 0..=MAX_SOURCE_ENTRIES {
            if i > 0 {
                entries.push(',');
            }
            entries.push_str(&format!(r#"{{"appId":{},"name":"s{}"}}"#, 1_000_000 + i, i));
        }
        entries.push(']');
        let body = format!(r#"{{"entries":{entries}}}"#);
        let error = parse_manifest("s", body.as_bytes()).unwrap_err();
        assert!(matches!(error, ManifestError::Validation(_)), "{error:?}");

        let oversized = vec![b' '; MAX_MANIFEST_BYTES + 1];
        assert!(matches!(
            parse_manifest("s", &oversized),
            Err(ManifestError::TooLarge(_))
        ));
    }

    #[test]
    fn source_urls_must_use_https() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        assert!(matches!(
            catalog.add_source("http://example.com/servers.json", "x", true, &path),
            Err(CatalogError::InvalidSourceUrl(_))
        ));
        assert!(matches!(
            catalog.add_source("https://", "x", true, &path),
            Err(CatalogError::InvalidSourceUrl(_))
        ));
        assert!(catalog.sources().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn source_lifecycle_persists_and_hides_disabled_entries() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        let source = catalog
            .add_source("https://example.com/servers.json", "社区仓库", true, &path)
            .unwrap();
        assert_eq!(catalog.sources().len(), 1);
        assert_eq!(source.display_name(), "社区仓库");
        assert!(catalog.source_by_id(&source.id).is_some());

        let entries = vec![manifest_entry(999_001, "Community Server", &source.id)];
        let count = catalog
            .apply_source_entries(
                &source.id,
                entries,
                Some("\"etag-1\"".into()),
                Some("Mon, 01 Dec 2026 00:00:00 GMT".into()),
                1_700_000_000,
                &path,
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(catalog
            .search("community server")
            .iter()
            .any(|entry| entry.app_id == 999_001));
        assert_eq!(
            catalog
                .entry_source_label(catalog.find(999_001).unwrap())
                .as_deref(),
            Some("社区仓库")
        );
        let loaded = Catalog::load(&path);
        assert_eq!(loaded.sources().len(), 1);
        assert_eq!(loaded.sources()[0].etag.as_deref(), Some("\"etag-1\""));
        assert!(loaded.find(999_001).is_some());

        // Disabling hides entries immediately; re-enabling restores them with
        // no fetch because the snapshot stays on disk.
        catalog
            .set_source_enabled(&source.id, false, &path)
            .unwrap();
        assert!(catalog.find(999_001).is_none());
        assert!(catalog.all_entries().all(|entry| entry.app_id != 999_001));
        assert!(catalog.search("community").is_empty());
        assert!(Catalog::load(&path).find(999_001).is_none());
        catalog.set_source_enabled(&source.id, true, &path).unwrap();
        assert!(catalog.find(999_001).is_some());

        // Removing the source drops its entries and validators.
        catalog.remove_source(&source.id, &path).unwrap();
        assert!(catalog.sources().is_empty());
        assert!(catalog.find(999_001).is_none());
        let reloaded = Catalog::load(&path);
        assert!(reloaded.sources().is_empty());
        assert!(reloaded.find(999_001).is_none());
    }

    #[test]
    fn custom_and_featured_outrank_remote_entries() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        let source = catalog
            .add_source("https://example.com/a.json", "A", true, &path)
            .unwrap();
        catalog
            .apply_source_entries(
                &source.id,
                vec![
                    manifest_entry(740, "Remote CS2", &source.id),
                    manifest_entry(999_001, "Remote only", &source.id),
                ],
                None,
                None,
                10,
                &path,
            )
            .unwrap();
        // Featured 740 wins and no duplicate row appears.
        assert_eq!(
            catalog
                .all_entries()
                .filter(|entry| entry.app_id == 740)
                .count(),
            1
        );
        assert_ne!(catalog.find(740).unwrap().name, "Remote CS2");
        // A custom entry shadows the remote entry of the same App ID.
        catalog
            .save_custom(CatalogEntry::manual(999_001, "My custom"))
            .unwrap();
        assert_eq!(catalog.find(999_001).unwrap().name, "My custom");
        assert_eq!(
            catalog
                .all_entries()
                .filter(|entry| entry.app_id == 999_001)
                .count(),
            1
        );
        assert!(catalog.search("remote only").is_empty());
        // The custom entry still persists through a snapshot commit.
        catalog
            .note_source_unchanged(&source.id, 20, &path)
            .unwrap();
        let reloaded = Catalog::load(&path);
        assert_eq!(reloaded.find(999_001).unwrap().name, "My custom");
    }

    #[test]
    fn earlier_source_wins_and_disabling_it_reveals_the_later_source() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        let first = catalog
            .add_source("https://example.com/first.json", "First", true, &path)
            .unwrap();
        let second = catalog
            .add_source("https://example.com/second.json", "Second", true, &path)
            .unwrap();
        catalog
            .apply_source_entries(
                &first.id,
                vec![manifest_entry(999_001, "First name", &first.id)],
                None,
                None,
                10,
                &path,
            )
            .unwrap();
        catalog
            .apply_source_entries(
                &second.id,
                vec![
                    manifest_entry(999_001, "Second name", &second.id),
                    manifest_entry(999_002, "Second only", &second.id),
                ],
                None,
                None,
                10,
                &path,
            )
            .unwrap();
        assert_eq!(catalog.find(999_001).unwrap().name, "First name");
        assert_eq!(
            catalog
                .all_entries()
                .filter(|entry| entry.app_id == 999_001)
                .count(),
            1
        );
        assert_eq!(catalog.find(999_002).unwrap().name, "Second only");
        // Disabling the earlier source reveals the later source's entry.
        catalog.set_source_enabled(&first.id, false, &path).unwrap();
        assert_eq!(catalog.find(999_001).unwrap().name, "Second name");
        // Refreshing the second source replaces only its own entries.
        catalog
            .apply_source_entries(
                &second.id,
                vec![manifest_entry(999_002, "Second updated", &second.id)],
                None,
                None,
                20,
                &path,
            )
            .unwrap();
        assert!(catalog.find(999_001).is_none());
        assert_eq!(catalog.find(999_002).unwrap().name, "Second updated");
    }

    #[test]
    fn failed_fetch_keeps_the_last_successful_snapshot() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        let source = catalog
            .add_source("https://example.com/s.json", "S", true, &path)
            .unwrap();
        catalog
            .apply_source_entries(
                &source.id,
                vec![manifest_entry(999_001, "Kept", &source.id)],
                Some("\"e1\"".into()),
                None,
                100,
                &path,
            )
            .unwrap();
        catalog
            .record_source_error(&source.id, "network down", &path)
            .unwrap();
        let stored = catalog.source_by_id(&source.id).unwrap();
        assert_eq!(stored.last_error.as_deref(), Some("network down"));
        assert_eq!(stored.last_fetched_at, Some(100));
        assert!(catalog.find(999_001).is_some());
        // A 304 refreshes the timestamp and clears the error, keeping entries.
        catalog
            .note_source_unchanged(&source.id, 200, &path)
            .unwrap();
        let stored = catalog.source_by_id(&source.id).unwrap();
        assert_eq!(stored.last_error, None);
        assert_eq!(stored.last_fetched_at, Some(200));
        assert_eq!(stored.etag.as_deref(), Some("\"e1\""));
        assert!(catalog.find(999_001).is_some());
        let reloaded = Catalog::load(&path);
        assert!(reloaded.find(999_001).is_some());
        assert_eq!(reloaded.sources()[0].last_fetched_at, Some(200));
    }

    #[test]
    fn catalog_files_without_source_fields_still_load() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        fs::write(
            &path,
            br#"{"schemaVersion":1,"featuredRevision":3,"featured":[],"custom":[],"metadata":{}}"#,
        )
        .unwrap();
        let catalog = Catalog::load(&path);
        assert!(catalog.warning().is_none());
        assert!(catalog.sources().is_empty());
        assert!(catalog.remote().is_empty());
        // Saving adds the new fields without changing the schema version.
        catalog.save_to(&path).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["schemaVersion"], 1);
        assert!(raw["sources"].is_array());
        assert!(raw["remote"].is_array());
    }

    #[test]
    fn a_url_can_only_be_added_once_and_a_disabled_source_stays_disabled() {
        let temp = TempDir::new();
        let path = temp.0.join("catalog.json");
        let mut catalog = Catalog::offline();
        let source = catalog
            .add_source("https://example.com/servers.json", "社区仓库", false, &path)
            .unwrap();
        assert!(!source.enabled);
        assert!(matches!(
            catalog.add_source("https://example.com/servers.json", "重复", true, &path),
            Err(CatalogError::DuplicateSourceUrl(_))
        ));
        assert_eq!(catalog.sources().len(), 1);
        let reloaded = Catalog::load(&path);
        assert_eq!(reloaded.sources().len(), 1);
        assert!(!reloaded.sources()[0].enabled);
    }

    #[test]
    fn the_recommended_source_manifest_parses_and_does_not_repeat_the_builtin_list() {
        let body = include_str!("../catalog/community-servers.json");
        let manifest = parse_manifest("recommended", body.as_bytes()).unwrap();
        assert!(
            !manifest.entries.is_empty(),
            "the recommended manifest must offer something"
        );
        let featured: BTreeSet<u32> = builtin_featured()
            .iter()
            .map(|entry| entry.app_id)
            .collect();
        for entry in &manifest.entries {
            assert!(
                !featured.contains(&entry.app_id),
                "App {} is already built in; the manifest only supplements it",
                entry.app_id
            );
            assert!(!entry.windows_verified);
            assert!(entry.protected_paths.is_empty());
        }
        assert!(
            RECOMMENDED_SOURCE_URL.ends_with(RECOMMENDED_SOURCE_PATH),
            "the recommended URL must point at the manifest this repo ships"
        );
        assert!(is_https_url(RECOMMENDED_SOURCE_URL));
    }
}
