//! Read-only Steam app metadata used for the version column.
//!
//! The downloader itself never needs this module: SteamCMD is authoritative for
//! what is on disk. The UI wants to show "the public branch is on build N, last
//! updated <date>" before a 30 GB download starts, and the official
//! `api.steampowered.com` endpoints are frequently unreachable from mainland
//! networks, so the public app-info mirror is used as a best-effort source.
//! Every failure is reported as `Err` and the caller keeps its last cache.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::stream::{self, StreamExt};
use serde_json::Value;

/// Public app-info mirror: `https://api.steamcmd.net/v1/info/<appid>`.
pub const APP_INFO_ENDPOINT: &str = "https://api.steamcmd.net/v1/info/";

const USER_AGENT: &str = concat!("Steamserver-Downloader/", env!("CARGO_PKG_VERSION"));

/// The subset of Valve's app info the UI can reason about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppInfo {
    pub app_id: u32,
    pub name: Option<String>,
    pub install_dir: Option<String>,
    /// Public branch build id; the number SteamCMD writes into the local ACF.
    pub build_id: Option<u64>,
    /// Unix timestamp of the last public build.
    pub build_time: Option<i64>,
    /// Global change number of the response; monotonic across builds.
    pub change_number: Option<u64>,
}

impl AppInfo {
    pub fn is_usable(&self) -> bool {
        self.app_id > 0 && (self.build_id.is_some() || self.name.is_some())
    }

    /// Parse one `api.steamcmd.net` response. Values arrive as strings.
    pub fn parse(app_id: u32, body: &[u8]) -> Result<Self> {
        let root: Value =
            serde_json::from_slice(body).context("app info response is not valid JSON")?;
        let entry = root
            .get("data")
            .and_then(|data| data.get(app_id.to_string()))
            .ok_or_else(|| anyhow!("app info response has no entry for App {app_id}"))?;
        let build = entry
            .get("depots")
            .and_then(|depots| depots.get("branches"))
            .and_then(|branches| branches.get("public"));
        Ok(Self {
            app_id,
            name: entry
                .get("common")
                .and_then(|common| common.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            install_dir: entry
                .get("config")
                .and_then(|config| config.get("installdir"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            build_id: build
                .and_then(|value| value.get("buildid"))
                .and_then(as_u64),
            build_time: build
                .and_then(|value| value.get("timeupdated"))
                .and_then(as_i64),
            change_number: entry.get("_change_number").and_then(as_u64),
        })
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Blocking-free HTTP client for the app-info mirror.
pub struct AppInfoClient {
    http: reqwest::Client,
    endpoint: String,
}

impl AppInfoClient {
    pub fn new() -> Result<Self> {
        Self::with_proxy(None)
    }

    pub fn with_proxy(proxy_url: Option<&str>) -> Result<Self> {
        Self::with_endpoint_and_proxy(APP_INFO_ENDPOINT, proxy_url)
    }

    /// Same client against another base URL; used by tests and by a future
    /// offline mirror.
    pub fn with_endpoint(endpoint: impl Into<String>) -> Result<Self> {
        Self::with_endpoint_and_proxy(endpoint, None)
    }

    fn with_endpoint_and_proxy(
        endpoint: impl Into<String>,
        proxy_url: Option<&str>,
    ) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8));
        if let Some(proxy_url) = proxy_url.map(str::trim).filter(|value| !value.is_empty()) {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy_url)
                    .with_context(|| format!("invalid proxy URL: {proxy_url}"))?,
            );
        }
        let http = builder
            .build()
            .context("failed to build the app info HTTP client")?;
        Ok(Self {
            http,
            endpoint: endpoint.into(),
        })
    }

    pub async fn fetch(&self, app_id: u32) -> Result<AppInfo> {
        if app_id == 0 {
            bail!("App ID must be greater than zero");
        }
        let url = format!("{}{app_id}", self.endpoint);
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("app info request failed for App {app_id}"))?;
        if !response.status().is_success() {
            bail!(
                "app info for App {app_id} returned HTTP {}",
                response.status()
            );
        }
        let body = response
            .bytes()
            .await
            .with_context(|| format!("app info body could not be read for App {app_id}"))?;
        let info = AppInfo::parse(app_id, &body)?;
        if !info.is_usable() {
            bail!("app info for App {app_id} contained no build information");
        }
        Ok(info)
    }

    /// Fetch many ids with bounded concurrency. Results keep the input order so
    /// the caller can merge them deterministically.
    pub async fn fetch_many(
        &self,
        app_ids: &[u32],
        concurrency: usize,
    ) -> Vec<(u32, Result<AppInfo>)> {
        let concurrency = concurrency.max(1);
        let mut results: Vec<(u32, Result<AppInfo>)> = stream::iter(app_ids.iter().copied())
            .map(|app_id| async move { (app_id, self.fetch(app_id).await) })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        results.sort_by_key(|(app_id, _)| *app_id);
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "data": {
            "740": {
                "_change_number": 33485086,
                "appid": "740",
                "common": {"name": "Counter-Strike Global Offensive - Dedicated Server"},
                "config": {"installdir": "Counter-Strike Global Offensive Beta - Dedicated Server"},
                "depots": {
                    "731": {"manifests": {"public": {"gid": "1224088799001669801"}}},
                    "branches": {"public": {"buildid": "12426148", "timeupdated": "1697161507"}}
                }
            }
        }
    }"#;

    #[test]
    fn parses_build_id_name_and_install_dir() {
        let info = AppInfo::parse(740, SAMPLE.as_bytes()).unwrap();
        assert_eq!(info.app_id, 740);
        assert_eq!(info.build_id, Some(12_426_148));
        assert_eq!(info.build_time, Some(1_697_161_507));
        assert_eq!(info.change_number, Some(33_485_086));
        assert_eq!(
            info.name.as_deref(),
            Some("Counter-Strike Global Offensive - Dedicated Server")
        );
        assert_eq!(
            info.install_dir.as_deref(),
            Some("Counter-Strike Global Offensive Beta - Dedicated Server")
        );
        assert!(info.is_usable());
    }

    #[test]
    fn numeric_values_are_accepted_too() {
        let body = br#"{"data":{"1":{"common":{"name":"X"},"depots":{"branches":{"public":{"buildid":42,"timeupdated":1700000000}}}}}}"#;
        let info = AppInfo::parse(1, body).unwrap();
        assert_eq!(info.build_id, Some(42));
        assert_eq!(info.build_time, Some(1_700_000_000));
    }

    #[test]
    fn missing_app_is_an_error_not_a_panic() {
        let error = AppInfo::parse(999, SAMPLE.as_bytes())
            .unwrap_err()
            .to_string();
        assert!(error.contains("999"), "{error}");
        assert!(AppInfo::parse(740, b"not json").is_err());
    }

    #[test]
    fn empty_entry_is_not_usable() {
        let info = AppInfo::parse(5, br#"{"data":{"5":{}}}"#).unwrap();
        assert!(!info.is_usable());
        assert_eq!(info.build_id, None);
    }

    #[test]
    fn zero_app_id_is_rejected_by_the_client() {
        let client = AppInfoClient::with_endpoint("http://127.0.0.1:1/").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(client.fetch(0)).unwrap_err().to_string();
        assert!(error.contains("greater than zero"), "{error}");
    }
}
