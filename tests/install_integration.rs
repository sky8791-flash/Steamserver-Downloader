use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use steamserver_downloader::installer::{
    install_server, read_recovery_markers, InstallPhase, InstallRequest,
};
use steamserver_downloader::steamcmd::SteamcmdManager;
use tokio::sync::Mutex;

/// `FAKE_STEAMCMD_*` switches are process-wide, so every test that sets one
/// must hold this lock for the whole run or a parallel test inherits it.
static FAKE_STEAMCMD_ENV: Mutex<()> = Mutex::const_new(());

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "steamserver-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn fake_steamcmd() -> PathBuf {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let scratch = root.join("target").join("test-tmp");
        fs::create_dir_all(&scratch).unwrap();
        let output = scratch.join(format!("fake-steamcmd-{}.exe", std::process::id()));
        let status = std::process::Command::new("rustc")
            .arg("--edition=2021")
            .arg(root.join("examples").join("fake_steamcmd.rs"))
            .arg("-o")
            .arg(&output)
            .status()
            .expect("run rustc for fake SteamCMD");
        assert!(status.success(), "fake SteamCMD compilation failed");
        output
    })
    .clone()
}

async fn install_one(base: &Path, target: PathBuf) -> Result<()> {
    let staging_root = target.parent().unwrap().join(".staging");
    let manager = SteamcmdManager::manual(fake_steamcmd())?;
    let summary = install_server(
        &manager,
        InstallRequest {
            app_id: 740,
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
            stop_requested: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            task_directory: Some(base.join("scripts").join("install-740")),
            events: None,
        },
    )
    .await
    .context("install_server failed")?;
    assert_eq!(summary.phase, InstallPhase::Completed);
    assert!(summary
        .manifest_path
        .as_ref()
        .is_some_and(|path| path.is_file()));
    assert!(target
        .join("steamapps")
        .join("appmanifest_740.acf")
        .is_file());
    let journals = read_recovery_markers(&staging_root.join(".recovery"))?;
    assert!(journals.is_empty(), "completed install retired its journal");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn installs_into_default_custom_and_servers_root_directories() {
    let _guard = FAKE_STEAMCMD_ENV.lock().await;
    std::env::set_var("FAKE_STEAMCMD_LINES", "3");
    std::env::set_var("FAKE_STEAMCMD_LINE_PERIOD_MS", "0");
    let root = temp_root("install-paths");

    let default_target = root.join("default").join("servers").join("source");
    install_one(&root, default_target)
        .await
        .expect("default servers directory");

    let custom_target = root.join("custom-install").join("cs2");
    fs::create_dir_all(&custom_target).unwrap();
    install_one(&root, custom_target)
        .await
        .expect("custom installation directory");
    let staging_entries = fs::read_dir(root.join("custom-install").join(".staging"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        !staging_entries
            .iter()
            .any(|name| name.contains("empty-target")),
        "pre-existing empty target backup was not cleaned: {staging_entries:?}"
    );

    let custom_root_target = root.join("custom-root").join("servers").join("cs2");
    install_one(&root, custom_root_target)
        .await
        .expect("custom servers_root directory");

    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn marker_failure_cleans_the_new_staging_directory() {
    let root = temp_root("marker-failure");
    let target = root.join("custom").join("cs2");
    let staging_root = target.parent().unwrap().join(".staging");
    fs::create_dir_all(&staging_root).unwrap();
    fs::write(staging_root.join(".recovery"), b"not a directory").unwrap();
    let manager = SteamcmdManager::manual(fake_steamcmd()).unwrap();
    let result = install_server(
        &manager,
        InstallRequest {
            app_id: 740,
            target_dir: target,
            staging_root: staging_root.clone(),
            estimated_bytes: None,
            anonymous: true,
            username: None,
            password: None,
            beta_branch: None,
            beta_password: None,
            steam_guard_code: None,
            password_provider: None,
            stop_requested: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            task_directory: Some(root.join("scripts")),
            events: None,
        },
    )
    .await;
    assert!(result.is_err());
    let leftovers = fs::read_dir(&staging_root)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name() != ".recovery")
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "staging residue: {leftovers:?}");
    let _ = fs::remove_dir_all(root);
}

/// SteamCMD prints `No subscription` when the login has no license for the
/// App. Under an anonymous login that is not retryable and must be reported
/// as its own error so the UI can tell the user to switch to an account; under
/// an account login it is that account's licensing problem and must not be
/// labelled as anonymous rejection, or the UI would send the user in a circle.
#[tokio::test(flavor = "multi_thread")]
async fn no_subscription_is_labelled_by_login_mode() {
    let _guard = FAKE_STEAMCMD_ENV.lock().await;
    let root = temp_root("anonymous-rejected");
    let target = root.join("servers").join("anonymous");
    let staging_root = target.parent().unwrap().join(".staging");
    let manager = SteamcmdManager::manual(fake_steamcmd()).unwrap();

    std::env::set_var("FAKE_STEAMCMD_ANONYMOUS_REJECTED", "1");
    let anonymous = install_server(
        &manager,
        InstallRequest {
            app_id: 999_001,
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
            stop_requested: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            task_directory: Some(root.join("scripts")),
            events: None,
        },
    )
    .await;
    std::env::remove_var("FAKE_STEAMCMD_ANONYMOUS_REJECTED");

    let error = anonymous.expect_err("anonymous install must fail");
    assert!(
        error
            .downcast_ref::<steamserver_downloader::installer::AnonymousLoginRejected>()
            .is_some(),
        "expected AnonymousLoginRejected, got: {error:#}"
    );
    assert!(
        !target.exists(),
        "a rejected install must not publish a target directory"
    );
    let journals =
        steamserver_downloader::installer::read_recovery_markers(&staging_root.join(".recovery"))
            .unwrap();
    assert!(
        journals.is_empty(),
        "a failure before the first rename must retire its journal: {journals:?}"
    );

    let account_target = root.join("servers").join("account");
    let account_staging = account_target.parent().unwrap().join(".staging");
    std::env::set_var("FAKE_STEAMCMD_ANONYMOUS_REJECTED", "1");
    let result = install_server(
        &manager,
        InstallRequest {
            app_id: 999_001,
            target_dir: account_target.clone(),
            staging_root: account_staging.clone(),
            estimated_bytes: None,
            anonymous: false,
            username: Some("someone".into()),
            password: Some("secret".into()),
            beta_branch: None,
            beta_password: None,
            steam_guard_code: None,
            password_provider: None,
            stop_requested: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            task_directory: Some(root.join("scripts")),
            events: None,
        },
    )
    .await;
    std::env::remove_var("FAKE_STEAMCMD_ANONYMOUS_REJECTED");

    let error = result.expect_err("unlicensed account install must fail");
    assert!(
        error
            .downcast_ref::<steamserver_downloader::installer::AnonymousLoginRejected>()
            .is_none(),
        "account failures must not be reported as anonymous rejection: {error:#}"
    );
    let _ = fs::remove_dir_all(root);
}
