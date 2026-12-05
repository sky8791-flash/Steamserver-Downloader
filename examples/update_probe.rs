use std::path::PathBuf;

use anyhow::Result;
use steamserver_downloader::config::UpdateChannel;
use steamserver_downloader::updater::{GitHubClient, REPOSITORY};
use steamserver_downloader::VERSION;

#[tokio::main]
async fn main() -> Result<()> {
    let data_dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("usage: update_probe <data-dir>"),
    );
    let client = GitHubClient::new(REPOSITORY)?;
    let release = client.release_for_channel(UpdateChannel::Stable).await?;
    println!(
        "release {} newer_than_current={} assets={}",
        release.tag_name,
        release.version_is_newer(VERSION)?,
        release.assets.len()
    );
    let downloaded = client.download_release(&release, &data_dir).await?;
    println!(
        "verified {} bytes={} sha256={} path={}",
        downloaded.asset.name,
        downloaded.size,
        downloaded.sha256,
        downloaded.path.display()
    );
    Ok(())
}
