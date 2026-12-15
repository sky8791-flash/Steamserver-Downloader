//! Crash-safe filesystem helpers shared by JSON stores and diagnostics.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Publish a fully synced same-directory temporary file while retaining the old
/// destination until publication succeeds. If publication fails the old file
/// is restored; if restoration also fails the backup is retained and named in
/// the returned error.
pub fn replace_existing(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_existing_with(path, bytes, |_| Ok(()))
}

/// Like [`replace_existing`], with a hook that may harden the synced temporary
/// file before it is published. The hook cannot replace the destination.
pub fn replace_existing_with<F>(path: &Path, bytes: &[u8], configure: F) -> io::Result<()>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replacement destination is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let temporary = parent.join(unique_nonce(path, "tmp"));
    let backup = parent.join(unique_nonce(path, "bak"));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        configure(&temporary)?;
        let had_old = match fs::symlink_metadata(path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if had_old {
            fs::rename(path, &backup)?;
        }
        match fs::rename(&temporary, path) {
            Ok(()) => {
                if had_old {
                    let _ = fs::remove_file(&backup);
                }
                Ok(())
            }
            Err(error) => {
                if had_old {
                    if let Err(restore_error) = fs::rename(&backup, path) {
                        return Err(io::Error::new(
                            error.kind(),
                            format!(
                                "publication failed ({error}); restoring old file failed ({restore_error}); backup retained at {}",
                                backup.display()
                            ),
                        ));
                    }
                }
                Err(error)
            }
        }
    })();
    let _ = fs::remove_file(&temporary);
    result
}

fn unique_nonce(path: &Path, extension: &str) -> String {
    format!(
        ".{}.{}.{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        extension
    )
}
