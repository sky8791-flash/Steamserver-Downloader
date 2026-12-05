use std::path::PathBuf;

use anyhow::{Context, Result};
use steamserver_downloader::installer::read_recovery_markers;
use steamserver_downloader::installer::{
    recover, validate_manifest, ManifestValidation, RecoveryAction,
};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let root = PathBuf::from(args.next().context("missing recovery root")?);
    let session = args
        .next()
        .context("missing session id")?
        .to_string_lossy()
        .into_owned();
    let task_id = args
        .next()
        .map(|value| value.to_string_lossy().into_owned());
    let action = match args
        .next()
        .map(|value| value.to_string_lossy().into_owned())
    {
        Some(value) if value.eq_ignore_ascii_case("complete") => RecoveryAction::CompleteSwitch,
        _ => RecoveryAction::DiscardStaging,
    };
    let task_script = task_id.as_deref().and_then(|task_id| {
        root.parent()
            .map(|staging| staging.join(format!("script-{task_id}")))
    });
    let summary = match recover(&root, &session, action) {
        Ok(summary) => Some(summary),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            // A journal can already have been retired by the application. The
            // remaining diagnostic purpose is removing its temporary script.
            None
        }
        Err(error) => return Err(error),
    };
    // The application retires a successfully applied journal. Mirror that
    // final bookkeeping step so this diagnostic utility is idempotent.
    if let Some(marker) = read_recovery_markers(&root)?
        .into_iter()
        .find(|state| state.session_id == session)
        .map(|state| root.join(format!("recovery-{}.json", state.session_id)))
    {
        std::fs::remove_file(&marker)
            .with_context(|| format!("failed to retire recovery journal {}", marker.display()))?;
    }
    if let Some(script_dir) = task_script {
        if script_dir.is_dir() {
            std::fs::remove_dir_all(&script_dir).with_context(|| {
                format!(
                    "failed to remove temporary task directory {}",
                    script_dir.display()
                )
            })?;
        }
    }
    if let Some(summary) = summary {
        if let Some(manifest) = summary.manifest_path.as_deref() {
            let validation = validate_manifest(manifest, summary.app_id)?;
            if validation != ManifestValidation::Valid {
                return Err(anyhow::anyhow!(
                    "published manifest failed validation: {} ({validation:?})",
                    manifest.display()
                ));
            }
        }
        println!(
            "recovered App {} at {}",
            summary.app_id,
            summary.target_dir.display()
        );
    } else {
        println!("recovery journal was already retired");
    }
    Ok(())
}
