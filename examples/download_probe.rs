//! Real anonymous download probe.
//!
//! Usage:
//! `cargo run --example download_probe -- <steamcmd.exe> <app-id> [target] [staging-root]`
//!
//! Without explicit directories the probe downloads into
//! `%TEMP%\steamserver-downloader-probe\app-<app-id>`. Every directory this run
//! creates is removed again when the process exits, whether the download
//! succeeded, failed or panicked. Set `DOWNLOAD_PROBE_KEEP=1` to keep the tree
//! for inspection; `DOWNLOAD_PROBE_STOP_FILE` still requests an early stop.
//!
//! This example uses the same installer/service path as the application. It is
//! intentionally anonymous-only so no credentials are written to command lines,
//! environment variables, or logs.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use steamserver_downloader::installer::{install_server, InstallRequest};
use steamserver_downloader::process::ProcessEvent;
use steamserver_downloader::steamcmd::{EventForwarder, SteamcmdManager};

/// Directories this run is about to create; removed again when it exits.
struct ProbeWorkspace {
    created: Vec<PathBuf>,
}

impl ProbeWorkspace {
    fn new() -> Self {
        Self {
            created: Vec::new(),
        }
    }

    /// Record `path` and every missing ancestor, so a download into a fresh
    /// `probe\app-90\target` tree leaves nothing behind. Existing directories
    /// are never recorded: the probe only removes what it created itself.
    fn record_created(&mut self, path: &Path) {
        let mut candidate = Some(path.to_path_buf());
        while let Some(current) = candidate {
            if current.exists() || !is_safe_to_remove(&current) {
                break;
            }
            if !self.created.contains(&current) {
                self.created.push(current.clone());
            }
            candidate = current.parent().map(Path::to_path_buf);
        }
    }
}

impl Drop for ProbeWorkspace {
    fn drop(&mut self) {
        // Shallowest first: removing the workspace root also covers its
        // children, and missing paths are simply skipped.
        self.created.sort_by_key(|path| path.components().count());
        for path in std::mem::take(&mut self.created) {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => eprintln!("removed probe directory {}", path.display()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!(
                    "failed to remove probe directory {}: {error}",
                    path.display()
                ),
            }
        }
    }
}

/// Refuse drive roots and other top-level directories so a mistyped argument
/// can never turn into a wipe of a whole volume.
fn is_safe_to_remove(path: &Path) -> bool {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(current) => current.join(path),
            Err(_) => return false,
        }
    };
    absolute.components().count() >= 3
}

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
    if app_id == 0 {
        bail!("App ID must be greater than zero");
    }
    let default_root = std::env::temp_dir()
        .join("steamserver-downloader-probe")
        .join(format!("app-{app_id}"));
    let target = arguments
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_root.join("target"));
    let staging_root = arguments
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_root.join("staging"));
    let task_directory = staging_root.join(format!("probe-script-{app_id}"));
    let keep = std::env::var_os("DOWNLOAD_PROBE_KEEP").is_some();
    let mut workspace = ProbeWorkspace::new();
    if keep {
        println!(
            "keeping probe directories (DOWNLOAD_PROBE_KEEP is set): target={} staging={}",
            target.display(),
            staging_root.display()
        );
    } else {
        workspace.record_created(&target);
        workspace.record_created(&staging_root);
        workspace.record_created(&task_directory);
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
            task_directory: Some(task_directory),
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
    if keep {
        println!(
            "kept probe directories: target={} staging={}",
            target.display(),
            staging_root.display()
        );
    }
    Ok(())
}
