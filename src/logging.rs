//! Bounded per-task logs and deterministic secret redaction.
//!
//! The writer rotates before appending, retains one `.1` archive, and caps the
//! pair at approximately 40 MiB. Every line passes through [`redact`] so
//! passwords, Steam Guard codes, session tokens, and auth URLs never reach disk.

use regex::Regex;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

pub const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;
pub const TASK_LOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub const REDACTED: &str = "[REDACTED]";

/// Delete expired task logs, rotated archives and per-run `script-*`
/// directories. Diagnostics JSON and unrelated files remain untouched.
pub fn cleanup_old_logs(dir: &Path, retention: Duration) -> io::Result<usize> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let cutoff = SystemTime::now()
        .checked_sub(retention)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut removed = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if file_type.is_dir() && name.starts_with("script-") {
            if entry.metadata()?.modified()? < cutoff {
                fs::remove_dir_all(entry.path())?;
                removed += 1;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if !(name.ends_with(".log")
            || name
                .rsplit_once(".log.")
                .is_some_and(|(_, suffix)| suffix.chars().all(|c| c.is_ascii_digit())))
        {
            continue;
        }
        if entry.metadata()?.modified()? < cutoff {
            fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn redact(input: &str) -> String {
    static KEY_VALUE: OnceLock<Regex> = OnceLock::new();
    static AUTH_URL: OnceLock<Regex> = OnceLock::new();
    static GUARD: OnceLock<Regex> = OnceLock::new();
    static BEARER: OnceLock<Regex> = OnceLock::new();
    static STEAM_LOGIN: OnceLock<Regex> = OnceLock::new();

    let key_value = KEY_VALUE.get_or_init(|| {
        // The key may be wrapped in quotes (`{"password":"..."}`) and the
        // separator may follow a closing quote, so the optional quote belongs to
        // the separator group and is preserved in the replacement.
        Regex::new(r#"(?i)\b(password|passwd|pwd|betapassword|steamguard|guard_code|two_factor_code|auth_code|access_token|refresh_token|session_token|sessionid|api_key|secret|login_key|client_key)\b([\"']?\s*[=:]\s*)(?:"[^"]*"|'[^']*'|[^\s,;&}]+)"#).unwrap()
    });
    let auth_url = AUTH_URL.get_or_init(|| {
        Regex::new(r#"(?i)(https?://[^\s"'<>]*\b(?:sso|login|auth|oauth2?|openid|redirect|callback|redirect_uri|return_url|continue|token|code|key|signature|sig)\b[^\s"'<>]*)"#).unwrap()
    });
    let guard = GUARD.get_or_init(|| Regex::new(r"(?i)\b(steam\s*guard|guard|2fa|two[- ]factor)\s*(?:code)?\s*[:=]?\s*([A-Z0-9]{5,8})\b").unwrap());
    let bearer =
        BEARER.get_or_init(|| Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+").unwrap());
    let steam_login =
        STEAM_LOGIN.get_or_init(|| Regex::new(r#"(?im)(^\s*login\s+[^\s]+)\s+[^\r\n]+"#).unwrap());

    let mut output = key_value.replace_all(input, "$1$2[REDACTED]").into_owned();
    output = guard.replace_all(&output, "$1 [REDACTED]").into_owned();
    output = bearer.replace_all(&output, "$1 [REDACTED]").into_owned();
    // Remove authentication URLs completely; their query contains credentials.
    output = auth_url
        .replace_all(&output, "[REDACTED_AUTH_URL]")
        .into_owned();
    output = steam_login
        .replace_all(&output, "login [REDACTED]")
        .into_owned();
    output
}

/// Case-insensitive replacement preserving safe, readable diagnostic context.
/// The matched secret value is consumed up to the next separator/whitespace so
/// no fragment of it survives after the `[REDACTED]` marker.
pub fn redact_key_value(input: &str, key: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = key.to_ascii_lowercase();
    if needle.is_empty() {
        return input.to_owned();
    }
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(&needle) {
        let start = cursor + relative;
        output.push_str(&input[cursor..start]);
        let after = &input[start + needle.len()..];
        let trimmed = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if let Some(rest) = trimmed
            .strip_prefix('=')
            .or_else(|| trimmed.strip_prefix(':'))
        {
            let leading = &after[..after.len() - trimmed.len()];
            output.push_str(&input[start..start + needle.len()]);
            output.push_str(leading);
            output.push('=');
            output.push_str(REDACTED);
            let value_start = input.len() - rest.len();
            cursor = value_start + secret_value_len(rest);
        } else {
            output.push_str(&input[start..start + needle.len()]);
            cursor = start + needle.len();
        }
    }
    output.push_str(&input[cursor..]);
    output
}

/// Byte length of the secret that follows a key separator. Quoted values end at
/// their closing quote; bare values end at the next separator, terminator, or
/// whitespace.
fn secret_value_len(rest: &str) -> usize {
    let mut chars = rest.char_indices();
    if let Some((_, quote)) = chars.next() {
        if quote == '"' || quote == '\'' {
            for (index, ch) in chars {
                if ch == quote {
                    return index + ch.len_utf8();
                }
            }
            return rest.len();
        }
    }
    rest.find(|c: char| {
        c.is_whitespace() || c == ',' || c == ';' || c == '&' || c == '}' || c == ']'
    })
    .unwrap_or(rest.len())
}

#[derive(Debug, Clone)]
pub struct TaskLogWriter {
    path: PathBuf,
    max_bytes: u64,
    written_bytes: u64,
}

impl TaskLogWriter {
    pub fn create(logs_dir: &Path, task_id: &str) -> io::Result<Self> {
        Self::with_limit(logs_dir, task_id, MAX_LOG_BYTES)
    }

    pub fn with_limit(logs_dir: &Path, task_id: &str, max_bytes: u64) -> io::Result<Self> {
        fs::create_dir_all(logs_dir)?;
        let path = safe_log_path(logs_dir, task_id);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written_bytes = file.metadata()?.len();
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1024),
            written_bytes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        let line = redact(line);
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        self.write_bytes(&bytes)
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Byte-oriented callers must receive the same secret protection as text
        // callers. Lossy decoding is intentional for arbitrary diagnostic bytes.
        let text = String::from_utf8_lossy(bytes);
        let safe = redact(&text);
        self.write_raw(safe.as_bytes())
    }

    fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() as u64 > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log record exceeds the per-file rotation limit",
            ));
        }
        if self.written_bytes + bytes.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(bytes)?;
        file.flush()?;
        self.written_bytes += bytes.len() as u64;
        Ok(())
    }

    /// Rotate without ever losing the current log. A failure to publish the
    /// archive (for example, an unexpected directory at that path) leaves the
    /// retired copy on disk and lets the writer continue with a fresh file.
    fn rotate(&mut self) -> io::Result<()> {
        let archive = self.path.with_extension("log.1");
        let retired = self
            .path
            .with_extension(format!("log.{}", uuid::Uuid::new_v4()));
        if self.path.exists() {
            fs::rename(&self.path, &retired)?;
        }
        if archive.exists() {
            // Best effort: a directory or locked file here must not discard the
            // just-retired log, which stays under its unique name.
            let _ = fs::remove_file(&archive);
        }
        if archive.exists() {
            tracing::warn!(
                path = %archive.display(),
                "log archive path is not replaceable; keeping the retired copy"
            );
        } else if let Err(error) = fs::rename(&retired, &archive) {
            tracing::warn!(
                path = %retired.display(),
                %error,
                "failed to publish rotated log; keeping the retired copy"
            );
        }
        self.written_bytes = 0;
        Ok(())
    }
}

/// Task IDs originate locally but can be user-influenced; keep them flat.
fn safe_log_path(logs_dir: &Path, task_id: &str) -> PathBuf {
    let sanitized = task_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let sanitized = if sanitized.is_empty() {
        "task"
    } else {
        &sanitized
    };
    logs_dir.join(format!("{sanitized}.log"))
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
                "steamserver-logging-{}-{}-{n}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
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

    #[test]
    fn redacts_common_secret_assignments() {
        let text = "password=hunter2; betapassword: secret; access_token=abc123";
        let output = redact(text);
        assert!(!output.contains("hunter2"));
        assert!(!output.contains("secret"));
        assert!(!output.contains("abc123"));
        assert!(output.contains("password="));
        assert_eq!(output.matches(REDACTED).count(), 3);
    }

    #[test]
    fn redacts_json_quoted_and_colon_values() {
        let text = r#"{"password":"s3cr3t","guard_code":"ABCDE"}"#;
        let output = redact(text);
        assert!(!output.contains("s3cr3t"));
        assert!(!output.contains("ABCDE"));
        assert!(output.contains("password"));
    }

    #[test]
    fn redacts_auth_urls_and_authorization_headers() {
        let text =
            "GET https://example.test/sso?token=secret&code=123 Authorization: Bearer abc.def";
        let output = redact(text);
        assert!(!output.contains("secret"));
        assert!(!output.contains("abc.def"));
        assert!(output.contains("[REDACTED_AUTH_URL]"));
        assert!(output.contains("Bearer [REDACTED]"));
    }

    #[test]
    fn redacts_steam_guard_and_login_commands() {
        let text = "Steam Guard code: AB123\nlogin user password";
        let output = redact(text);
        assert!(!output.contains("AB123"));
        assert!(!output.contains("password"));
        assert!(output.contains("[REDACTED]"));
    }

    #[test]
    fn ordinary_logs_are_preserved() {
        let text = "Update state (0x61) : App config state: 4";
        assert_eq!(redact(text), text);
        let text = " Connecting anonymously to public Steam servers...";
        assert_eq!(redact(text), text);
    }

    #[test]
    fn redacts_quoted_keys_with_optional_spacing_and_single_quotes() {
        // Guards the JSON/`key: value` forms accepted by the key-value rule:
        // a quoted key, an optional closing quote before the separator, and a
        // single-quoted value must all disappear completely.
        for text in [
            r#"{"password": "s3cr3t"}"#,
            r#"{'access_token': 'tok-123'}"#,
            r#"password = "p@ss word""#,
            r#"sessionId: "abc-999""#,
        ] {
            let output = redact(text);
            for secret in ["s3cr3t", "tok-123", "p@ss", "abc-999"] {
                assert!(!output.contains(secret), "{text} -> {output}");
            }
        }
    }

    #[test]
    fn targeted_key_redaction_is_case_insensitive() {
        assert_eq!(
            redact_key_value("PASSWORD=abc; rest=ok", "password"),
            "PASSWORD=[REDACTED]; rest=ok"
        );
        assert_eq!(redact_key_value("nothing here", "password"), "nothing here");
    }

    #[test]
    fn writer_rotates_at_configured_limit() {
        let temp = TempDir::new();
        let mut writer = TaskLogWriter::with_limit(&temp.0, "task-1", 1024).unwrap();
        writer.write_line(&"a".repeat(700)).unwrap();
        writer.write_line(&"b".repeat(700)).unwrap();
        assert_eq!(fs::read(writer.path()).unwrap().len(), 701);
        let archive = temp.0.join("task-1.log.1");
        assert_eq!(fs::read(archive).unwrap().len(), 701);
        writer.write_line(&"c".repeat(700)).unwrap();
        assert_eq!(fs::read(temp.0.join("task-1.log.1")).unwrap().len(), 701);
        assert_eq!(fs::read(writer.path()).unwrap().len(), 701);
    }

    #[test]
    fn writer_redacts_before_disk_write() {
        let temp = TempDir::new();
        let mut writer = TaskLogWriter::create(&temp.0, "safe-task").unwrap();
        writer.write_line("password=do-not-write").unwrap();
        let bytes = fs::read(writer.path()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("do-not-write"));
        assert!(text.contains(REDACTED));
    }

    #[test]
    fn writer_resumes_existing_log_size() {
        let temp = TempDir::new();
        let mut writer = TaskLogWriter::with_limit(&temp.0, "resume", 1024).unwrap();
        writer.write_line(&"a".repeat(500)).unwrap();
        drop(writer);
        let mut resumed = TaskLogWriter::with_limit(&temp.0, "resume", 1024).unwrap();
        assert_eq!(resumed.written_bytes(), 501);
        resumed.write_line(&"b".repeat(600)).unwrap();
        assert_eq!(resumed.written_bytes(), 601);
        assert!(temp.0.join("resume.log.1").exists());
    }

    #[test]
    fn oversized_records_are_rejected_without_truncating() {
        let temp = TempDir::new();
        let mut writer = TaskLogWriter::with_limit(&temp.0, "large", 1024).unwrap();
        assert!(writer.write_bytes(&vec![b'x'; 2048]).is_err());
        assert_eq!(fs::read(writer.path()).unwrap().len(), 0);
    }

    #[test]
    fn writer_redacts_byte_records() {
        let temp = TempDir::new();
        let mut writer = TaskLogWriter::with_limit(&temp.0, "bytes", 1024).unwrap();
        writer.write_bytes(b"password=do-not-write\n").unwrap();
        let bytes = fs::read(writer.path()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("do-not-write"));
        assert!(text.contains(REDACTED));
    }

    #[test]
    fn rotation_failure_preserves_current_log() {
        let temp = TempDir::new();
        let path = temp.0.join("task-1.log");
        fs::write(&path, b"old").unwrap();
        // An unexpected directory at the archive path makes publishing the
        // rotated copy impossible.
        fs::create_dir(temp.0.join("task-1.log.1")).unwrap();
        let mut writer = TaskLogWriter::with_limit(&temp.0, "task-1", 1024).unwrap();
        writer.write_line(&"b".repeat(700)).unwrap();
        writer.write_line(&"c".repeat(700)).unwrap();
        // Rotation must not fail the write and must not discard the retired
        // log: the new record lands in a fresh file, the old bytes survive
        // under a unique retired name.
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current.len(), 701);
        let retired: Vec<_> = fs::read_dir(&temp.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("task-1.log.")
            })
            .collect();
        assert!(
            retired.len() >= 2,
            "retired copy plus the blocking directory"
        );
        assert!(retired.iter().any(|entry| entry
            .path()
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext != "1")));
        assert!(temp.0.join("task-1.log.1").is_dir());
    }

    #[test]
    fn unsafe_task_ids_cannot_escape_log_directory() {
        let temp = TempDir::new();
        let writer = TaskLogWriter::create(&temp.0, "../../escape").unwrap();
        assert_eq!(writer.path(), temp.0.join("______escape.log"));
        assert!(writer.path().starts_with(&temp.0));
    }

    #[test]
    fn default_limit_is_twenty_mib() {
        assert_eq!(MAX_LOG_BYTES, 20 * 1024 * 1024);
    }

    #[test]
    fn cleanup_removes_expired_logs_only() {
        let temp = TempDir::new();
        let old = temp.0.join("old.log");
        let archive = temp.0.join("old.log.1");
        let current = temp.0.join("current.log");
        let diagnostic = temp.0.join("diagnostics.json");
        for path in [&old, &archive, &current, &diagnostic] {
            fs::write(path, b"data").unwrap();
        }
        let expired = SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(expired)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(expired)
            .unwrap();
        assert_eq!(cleanup_old_logs(&temp.0, TASK_LOG_RETENTION).unwrap(), 2);
        assert!(!old.exists());
        assert!(!archive.exists());
        assert!(current.exists());
        assert!(diagnostic.exists());
    }

    #[test]
    fn cleanup_removes_expired_script_directories() {
        let temp = TempDir::new();
        let script = temp.0.join("script-expired");
        fs::create_dir_all(&script).unwrap();
        fs::write(script.join("job.cfg"), b"data").unwrap();
        assert_eq!(cleanup_old_logs(&temp.0, Duration::ZERO).unwrap(), 1);
        assert!(!script.exists());
    }

    #[test]
    fn multiline_secrets_are_all_redacted() {
        let output = redact("password=one\naccess_token=two\nSteam Guard code: ABCDE");
        for secret in ["one", "two", "ABCDE"] {
            assert!(!output.contains(secret));
        }
        assert_eq!(output.matches(REDACTED).count(), 3);
    }
}
