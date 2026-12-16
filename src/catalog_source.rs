//! HTTPS fetching for user-added catalog manifests.
//!
//! Only metadata is downloaded and parsed; nothing in a manifest is executed.
//! Every failure is returned as a [`SourceError`] and the caller keeps the last
//! good snapshot.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::catalog::{
    is_https_url, parse_manifest, CatalogEntry, SourceError, SourceErrorKind, MAX_MANIFEST_BYTES,
};

const USER_AGENT: &str = concat!("Steamserver-Downloader/", env!("CARGO_PKG_VERSION"));
const REQUEST_TIMEOUT_SECONDS: u64 = 10;
const CONNECT_TIMEOUT_SECONDS: u64 = 8;

pub enum ManifestOutcome {
    Modified {
        entries: Vec<CatalogEntry>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified,
}

pub struct ManifestClient {
    http: reqwest::Client,
}

impl ManifestClient {
    pub fn with_proxy(proxy_url: Option<&str>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS));
        if let Some(proxy_url) = proxy_url.map(str::trim).filter(|value| !value.is_empty()) {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy_url)
                    .with_context(|| format!("invalid proxy URL: {proxy_url}"))?,
            );
        }
        let http = builder
            .build()
            .context("failed to build the manifest HTTP client")?;
        Ok(Self { http })
    }

    pub async fn fetch(
        &self,
        source_id: &str,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> std::result::Result<ManifestOutcome, SourceError> {
        let url = url.trim();
        if !is_https_url(url) {
            return Err(SourceError::new(
                SourceErrorKind::Validation,
                "manifest URL must use https://",
            ));
        }
        let mut request = self.http.get(url);
        if let Some(etag) = etag.map(str::trim).filter(|value| !value.is_empty()) {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = last_modified
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
        }
        let response = request
            .send()
            .await
            .map_err(|error| SourceError::new(SourceErrorKind::Network, error.to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(ManifestOutcome::NotModified);
        }
        if !status.is_success() {
            return Err(SourceError::new(
                SourceErrorKind::Network,
                format!("HTTP {}", status.as_u16()),
            ));
        }
        if let Some(length) = response.content_length() {
            if length > MAX_MANIFEST_BYTES as u64 {
                return Err(SourceError::new(
                    SourceErrorKind::Validation,
                    format!(
                        "manifest is {length} bytes, more than the {MAX_MANIFEST_BYTES} allowed"
                    ),
                ));
            }
        }
        let header = |name: reqwest::header::HeaderName| -> Option<String> {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let etag = header(reqwest::header::ETAG);
        let last_modified = header(reqwest::header::LAST_MODIFIED);
        let body = read_limited_body(response, MAX_MANIFEST_BYTES).await?;
        let manifest = parse_manifest(source_id, &body).map_err(SourceError::from)?;
        Ok(ManifestOutcome::Modified {
            entries: manifest.entries,
            etag,
            last_modified,
        })
    }
}

/// Read the body without letting a response that omits `Content-Length` grow
/// past the manifest limit in memory.
async fn read_limited_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, SourceError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| SourceError::new(SourceErrorKind::Network, error.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(SourceError::new(
                SourceErrorKind::Validation,
                format!("manifest is larger than the {limit} bytes allowed"),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_https_urls_are_rejected_before_any_request() {
        let client = ManifestClient::with_proxy(None).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for url in [
            "http://example.com/manifest.json",
            "ftp://example.com/x",
            "https://",
        ] {
            let error = runtime
                .block_on(client.fetch("source", url, None, None))
                .err()
                .expect("must be rejected");
            assert_eq!(error.kind, SourceErrorKind::Validation);
        }
    }

    #[test]
    fn a_chunked_body_without_length_is_still_capped() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            // No Content-Length: only the streaming read can enforce the cap.
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n4\r\nefgh\r\n0\r\n\r\n",
            );
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let response = runtime.block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}/"))
                .send()
                .await
                .unwrap()
        });
        assert!(response.content_length().is_none());
        let error = runtime
            .block_on(read_limited_body(response, 7))
            .unwrap_err();
        assert_eq!(error.kind, SourceErrorKind::Validation);
        server.join().unwrap();
    }
}
