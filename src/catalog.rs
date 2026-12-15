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
    pub custom: Vec<CatalogEntry>,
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
            custom: Vec::new(),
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
        Ok(())
    }

    pub fn all_entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.featured.iter().chain(self.custom.iter())
    }

    pub fn find(&self, app_id: u32) -> Option<&CatalogEntry> {
        self.all_entries().find(|entry| entry.app_id == app_id)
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
        if self.find(entry.app_id).is_some() {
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
        if candidate.find(entry.app_id).is_some() {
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
}
