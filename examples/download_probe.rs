//! Real anonymous download probe.
//!
//! Usage:
//! `cargo run --example download_probe -- <steamcmd.exe> <app-id> <target> <staging-root>`
//!
//! This example uses the same installer/service path as the application. It is
//! intentionally anonymous-only so no credentials are written to command lines,
//! environment variables, or logs.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use steamserver_downloader::installer::{install_server, InstallRequest};
use steamserver_downloader::process::ProcessEvent;
use steamserver_downloader::steamcmd::{EventForwarder, SteamcmdManager};

#[tokio::main]
async fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let steamcmd = arguments
        .next()
        .map(PathBuf::from)
        .context("missing steamcmd.exe path")?;
    let app_id: u32 = arguments
        .next()
        .context("missing App ID")?
        .to_string_lossy()
        .parse()
        .context("App ID must be an unsigned integer")?;
    let target = arguments
        .next()
        .map(PathBuf::from)
        .context("missing target directory")?;
    let staging_root = arguments
        .next()
        .map(PathBuf::from)
        .context("missing staging root")?;
    if app_id == 0 {
        bail!("App ID must be greater than zero");
    }

    let manager = SteamcmdManager::manual(&steamcmd)?;
    let activity = Arc::new(AtomicBool::new(false));
    if let Some(stop_file) = std::env::var_os("DOWNLOAD_PROBE_STOP_FILE").map(PathBuf::from) {
        let activity = activity.clone();
        std::thread::spawn(move || {
            while !activity.load(std::sync::atomic::Ordering::Acquire) {
                if stop_file.is_file() {
                    activity.store(true, std::sync::atomic::Ordering::Release);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
    let events = EventForwarder::new(|event| match event {
        ProcessEvent::Line { text, .. } => println!("{text}"),
        ProcessEvent::Progress(progress) => println!("{progress:?}"),
        ProcessEvent::State(state) => println!("state: {state:?}"),
        ProcessEvent::Error { message, .. } => eprintln!("error: {message}"),
        _ => {}
    });
    let summary = install_server(
        &manager,
        InstallRequest {
            app_id,
            target_dir: target.clone(),
            staging_root: staging_root.clone(),
            estimated_bytes: None,
            anonymous: true,
            username: None,
            password: None,
            beta_branch: None,
            beta_password: None,
            steam_guard_code: None,
            password_provider: None,
            stop_requested: Some(activity.clone()),
            task_directory: Some(staging_root.join(format!("probe-script-{app_id}"))),
            events: Some(events),
        },
    )
    .await?;

    println!(
        "completed App {} at {} (manifest: {})",
        summary.app_id,
        summary.target_dir.display(),
        summary
            .manifest_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "unknown".into())
    );
    Ok(())
}
