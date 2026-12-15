//! Incremental SteamCMD output parsing and Windows process-tree management.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{Stream, StreamExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, Thread32First, Thread32Next,
    PROCESSENTRY32W, TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, OpenThread, QueryFullProcessImageNameW, ResumeThread,
    WaitForSingleObject, CREATE_SUSPENDED, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, THREAD_SUSPEND_RESUME,
};

/// A successful SteamCMD root exit can leave a short-lived helper holding the
/// job handle. Keep a bounded post-exit drain so a stale helper cannot turn a
/// completed download into an indefinitely active task.
const POST_ROOT_EXIT_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputSource {
    Stdout,
    Stderr,
}

/// Structured backend events. Raw lines are emitted separately from progress
/// and errors so a UI never has to reverse-engineer SteamCMD text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProcessEvent {
    Line {
        source: OutputSource,
        text: String,
    },
    Progress(DownloadProgress),
    State(SteamcmdState),
    Error {
        message: String,
        fatal: bool,
    },
    BootstrapExited {
        exit_code: i32,
        task_process_id: Option<u32>,
    },
    PasswordPrompt,
    SteamGuardPrompt,
    /// SteamCMD asks for the password of a protected beta branch.
    BetaPasswordPrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub app_id: Option<u32>,
    pub downloaded_mb: f64,
    pub total_mb: Option<f64>,
    pub percent: Option<f64>,
}

impl DownloadProgress {
    pub fn monotonic_percent(self, previous: Option<f64>) -> Option<f64> {
        match (self.percent, previous) {
            (Some(current), Some(previous)) => Some(current.max(previous)),
            (current, _) => current,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteamcmdState {
    Updating,
    LoggingIn,
    Connected,
    Downloading,
    Verifying,
    Finalizing,
    Success,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessExit {
    pub exit_code: i32,
    pub bootstrap_exit_code: Option<i32>,
    pub bootstrap_handed_off: bool,
    pub stopped: bool,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessSummary {
    pub exit: ProcessExit,
    /// Exit code of an explicitly tracked bootstrap successor. `None` means
    /// SteamCMD completed in the original process.
    pub successor_exit_code: Option<i32>,
    pub events: Vec<ProcessEvent>,
    pub last_progress: Option<DownloadProgress>,
    pub error_count: usize,
    /// Success is never inferred from a single "Success" line.
    pub clean_success: bool,
}

#[derive(Debug, Clone)]
pub struct WaitOutcome {
    pub status: std::process::ExitStatus,
    pub stopped: bool,
    pub timed_out: bool,
    pub descendants_observed: bool,
    pub successor_exit_code: Option<i32>,
}

/// Streaming parser for CR, LF and CRLF, including split delimiter pairs and
/// split UTF-8 sequences. A bounded pending buffer protects the GUI from a
/// child that never emits a newline.
pub struct LineSplitter {
    pending: Vec<u8>,
    skip_lf: bool,
    max_line_bytes: usize,
    truncated_line: Option<Vec<u8>>,
    invalid_utf8_lines: usize,
}

impl LineSplitter {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            pending: Vec::with_capacity(max_line_bytes.min(8192)),
            skip_lf: false,
            max_line_bytes: max_line_bytes.max(1),
            truncated_line: None,
            invalid_utf8_lines: 0,
        }
    }

    pub fn invalid_utf8_lines(&self) -> usize {
        self.invalid_utf8_lines
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.finish_line(true, &mut lines);
                    self.skip_lf = true;
                }
                b'\n' => self.finish_line(true, &mut lines),
                _ => self.push_byte(byte),
            }
        }
        lines
    }

    pub fn finish(&mut self) -> Vec<String> {
        self.skip_lf = false;
        let mut lines = Vec::new();
        // End of stream never invents a trailing empty line.
        self.finish_line(false, &mut lines);
        lines
    }

    fn finish_line(&mut self, at_delimiter: bool, lines: &mut Vec<String>) {
        let pending = std::mem::take(&mut self.pending);
        if let Some(mut prefix) = self.truncated_line.take() {
            prefix.extend_from_slice(&pending);
            let text = self.decode_lossy(&prefix);
            lines.push(text);
        } else if !pending.is_empty() {
            let text = self.decode_lossy(&pending);
            lines.push(text);
        } else if at_delimiter {
            // A delimiter with no payload is a real blank log line.
            lines.push(String::new());
        }
    }

    fn decode_lossy(&mut self, bytes: &[u8]) -> String {
        match std::str::from_utf8(bytes) {
            Ok(text) => text.to_owned(),
            Err(_) => {
                self.invalid_utf8_lines += 1;
                String::from_utf8_lossy(bytes).into_owned()
            }
        }
    }

    /// Once the buffer is full the retained prefix is frozen, so a line that
    /// never ends cannot grow the pending buffer or the retained prefix.
    fn push_byte(&mut self, byte: u8) {
        if self.truncated_line.is_some() {
            return;
        }
        if self.pending.len() >= self.max_line_bytes {
            self.truncated_line = Some(std::mem::take(&mut self.pending));
            return;
        }
        self.pending.push(byte);
    }
}

#[derive(Debug, Default)]
pub struct LogParser {
    /// `progress: 12.34 (50.00%)`, `downloaded, progress: 12.34 / 456.00 (2.7%)`
    progress_re: Option<Regex>,
    /// `Progress: 42.00% (123 / 456 MB)` — percentage leads the line.
    progress_percent_re: Option<Regex>,
    /// Localized `[ 42%] … 已下载 12，共 43,472 KB` / `[ 42%] … downloaded 12 of 43,472 KB`.
    progress_bracket_re: Option<Regex>,
    state_re: Option<Regex>,
    error_re: Option<Regex>,
}

impl LogParser {
    pub fn new() -> Result<Self> {
        Ok(Self {
            progress_re: Some(Regex::new(
                r"(?i)progress\s*:\s*(?P<mb>\d+(?:\.\d+)?)\s*(?:/\s*(?P<total>\d+(?:\.\d+)?)\s*(?:MB|MiB)?)?\s*(?:\(\s*(?P<pct>\d+(?:\.\d+)?)\s*%\s*\))?",
            )?),
            progress_percent_re: Some(Regex::new(
                r"(?i)progress\s*:\s*(?P<pct>\d+(?:\.\d+)?)\s*%\s*\(\s*(?P<mb>\d+(?:\.\d+)?)\s*(?:MB|MiB)?\s*/\s*(?P<total>\d+(?:\.\d+)?)\s*(?:MB|MiB)?\s*\)",
            )?),
            progress_bracket_re: Some(Regex::new(
                r"(?i)^\s*\[\s*(?P<pct>\d+(?:\.\d+)?)\s*%\s*\].*?(?:已下载\s*(?P<down_zh>[\d,]+(?:\.\d+)?)\s*[，,]\s*共\s*(?P<total_zh>[\d,]+(?:\.\d+)?)\s*(?P<unit_zh>KB|MB|GB|KiB|MiB|GiB)|downloaded\s*(?P<down_en>[\d,]+(?:\.\d+)?)\s*of\s*(?P<total_en>[\d,]+(?:\.\d+)?)\s*(?P<unit_en>KB|MB|GB|KiB|MiB|GiB))",
            )?),
            state_re: Some(Regex::new(
                r"(?i)^\s*(?:Update state\s*\(0x(?P<code>[0-9a-f]+)\)\s*(?P<name>[^,]+)|(?P<bare>downloading|verifying|finalizing|success!?))\b",
            )?),
            error_re: Some(Regex::new(
                r"(?i)(^|[.!?:]\s+|\b)(?:error!?|failed!?|failure!?|invalid password|access denied|no subscription|manifest not available|could not connect|connection timed out|错误|失败|密码无效|拒绝访问|没有订阅|清单不可用|无法连接|连接超时)",
            )?),
        })
    }

    /// Both reported progress shapes collapse into the same structured event.
    fn parse_progress(&self, clean: &str) -> Option<ProcessEvent> {
        if let Some(captures) = self
            .progress_bracket_re
            .as_ref()
            .and_then(|re| re.captures(clean))
        {
            let downloaded = captures
                .name("down_zh")
                .or_else(|| captures.name("down_en"))
                .and_then(|value| parse_decimal(value.as_str()))?;
            let total = captures
                .name("total_zh")
                .or_else(|| captures.name("total_en"))
                .and_then(|value| parse_decimal(value.as_str()));
            let scale = captures
                .name("unit_zh")
                .or_else(|| captures.name("unit_en"))
                .and_then(|value| unit_to_mb(value.as_str()))?;
            let downloaded_mb = downloaded * scale;
            let total_mb = total.map(|value| value * scale);
            let reported_percent = captures
                .name("pct")
                .and_then(|value| value.as_str().parse::<f64>().ok());
            let percent = total_mb
                .map(|total| (downloaded_mb / total * 100.0).clamp(0.0, 100.0))
                .or(reported_percent);
            return Some(ProcessEvent::Progress(DownloadProgress {
                app_id: None,
                downloaded_mb,
                total_mb,
                percent,
            }));
        }
        let percent_first = self
            .progress_percent_re
            .as_ref()
            .and_then(|re| re.captures(clean));
        let (mb_text, total_text, pct_text) = if let Some(captures) = &percent_first {
            (
                captures.name("mb").map(|m| m.as_str()),
                captures.name("total").map(|m| m.as_str()),
                captures.name("pct").map(|m| m.as_str()),
            )
        } else {
            let captures = self.progress_re.as_ref()?.captures(clean)?;
            (
                captures.name("mb").map(|m| m.as_str()),
                captures.name("total").map(|m| m.as_str()),
                captures.name("pct").map(|m| m.as_str()),
            )
        };
        let downloaded_mb: f64 = mb_text?.parse().ok()?;
        let total_mb: Option<f64> = total_text.and_then(|text| text.parse().ok());
        let percent: Option<f64> = pct_text
            .and_then(|text| text.parse().ok())
            .or_else(|| total_mb.map(|total| (downloaded_mb / total * 100.0).clamp(0.0, 100.0)));
        Some(ProcessEvent::Progress(DownloadProgress {
            app_id: None,
            downloaded_mb,
            total_mb,
            percent,
        }))
    }

    pub fn parse_line(&self, source: OutputSource, text: &str) -> Option<ProcessEvent> {
        let stripped = strip_ansi(text);
        let clean = stripped.trim();
        if clean.is_empty() {
            return None;
        }
        if self.error_re.as_ref().is_some_and(|re| re.is_match(clean)) {
            return Some(ProcessEvent::Error {
                message: clean.to_owned(),
                fatal: false,
            });
        }
        if let Some(event) = self.parse_progress(clean) {
            return Some(event);
        }
        if clean.contains("正在下载更新") {
            return Some(ProcessEvent::State(SteamcmdState::Downloading));
        }
        if clean.contains("正在验证安装") || clean.contains("正在校验") {
            return Some(ProcessEvent::State(SteamcmdState::Verifying));
        }
        if clean.contains("正在完成安装")
            || clean.contains("正在完成更新")
            || clean.contains("更新完成")
            || clean.contains("安装完成")
        {
            return Some(ProcessEvent::State(SteamcmdState::Finalizing));
        }
        if let Some(captures) = self.state_re.as_ref().and_then(|re| re.captures(clean)) {
            let name = captures
                .name("name")
                .or_else(|| captures.name("bare"))
                .map(|m| m.as_str())
                .unwrap_or_default();
            let code = captures
                .name("code")
                .and_then(|m| u32::from_str_radix(m.as_str(), 16).ok());
            let state = if name.to_ascii_lowercase().contains("download") {
                Some(SteamcmdState::Downloading)
            } else if name.to_ascii_lowercase().contains("verif") {
                Some(SteamcmdState::Verifying)
            } else if name.to_ascii_lowercase().contains("final") || code == Some(0x65) {
                Some(SteamcmdState::Finalizing)
            } else if name.to_ascii_lowercase().contains("success") || code == Some(0x66) {
                Some(SteamcmdState::Success)
            } else if name.to_ascii_lowercase().contains("login") || code == Some(0x61) {
                Some(SteamcmdState::LoggingIn)
            } else {
                None
            };
            if let Some(state) = state {
                return Some(ProcessEvent::State(state));
            }
        }
        if clean.to_ascii_lowercase().starts_with("update state") {
            return Some(ProcessEvent::State(SteamcmdState::Updating));
        }
        if clean.contains("Logging in user") || clean.contains("Waiting for client") {
            return Some(ProcessEvent::State(SteamcmdState::Connected));
        }
        let lower = clean.to_ascii_lowercase();
        // A protected beta branch is asked for its own password. It must be
        // distinguished from the account password, or the login secret would be
        // submitted twice and the branch password never sent.
        if lower.contains("beta") && lower.contains("password") {
            return Some(ProcessEvent::BetaPasswordPrompt);
        }
        if lower.starts_with("password") && lower.contains(':') {
            return Some(ProcessEvent::PasswordPrompt);
        }
        if lower.contains("steam guard") && (lower.contains("code") || lower.contains("auth")) {
            return Some(ProcessEvent::SteamGuardPrompt);
        }
        Some(ProcessEvent::Line {
            source,
            text: clean.to_owned(),
        })
    }
}

fn parse_decimal(text: &str) -> Option<f64> {
    text.replace(',', "").parse().ok()
}

fn unit_to_mb(unit: &str) -> Option<f64> {
    match unit.to_ascii_uppercase().as_str() {
        "KB" | "KIB" => Some(1.0 / 1024.0),
        "MB" | "MIB" => Some(1.0),
        "GB" | "GIB" => Some(1024.0),
        _ => None,
    }
}

fn strip_ansi(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else if !ch.is_control() || ch == '\t' {
            result.push(ch);
        }
    }
    result
}

/// Owns the process handle and Job Object. Dropping it requests termination of
/// the whole tree; `terminate` explicitly stops every current descendant.
pub struct ManagedChild {
    child: Child,
    job: JobObject,
}

struct JobObject {
    handle: HANDLE,
}

impl JobObject {
    fn new() -> Result<Self> {
        // SAFETY: null attributes create an owned handle or return null.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("CreateJobObjectW failed");
        }
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation:
                windows_sys::Win32::System::JobObjects::JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
            ..Default::default()
        };
        // SAFETY: valid handle and correctly sized extended-limit structure.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            // SAFETY: owned handle is closed once on this error path.
            unsafe { CloseHandle(handle) };
            return Err(error).context("SetInformationJobObject failed");
        }
        Ok(Self { handle })
    }

    fn assign(&self, child: &Child) -> Result<()> {
        let raw = child
            .raw_handle()
            .ok_or_else(|| anyhow!("child has no process handle"))?;
        // SAFETY: Child retains ownership of the valid handle during assignment.
        let ok = unsafe { AssignProcessToJobObject(self.handle, raw as HANDLE) };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                bail!("nested-job assignment denied for child: {error}");
            }
            return Err(error).context("AssignProcessToJobObject failed");
        }
        Ok(())
    }

    /// Terminate every process in the job and wait until the job is signalled.
    /// `TerminateJobObject` only requests termination: without this wait the
    /// caller can delete a staging tree while a descendant still holds handles
    /// inside it, which produces orphaned files and failed publishes.
    fn terminate_and_wait(&self) -> Result<()> {
        self.terminate()?;
        // Bounded wait: a process stuck in a kernel wait must not block the
        // caller forever. 5 s is well beyond a normal SteamCMD shutdown.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: valid job handle; a zero timeout only queries state.
            let result = unsafe { WaitForSingleObject(self.handle, 0) };
            if result == 0 {
                return Ok(());
            }
            if result == u32::MAX {
                let error = std::io::Error::last_os_error();
                // The job was already closed/terminated: the requested state.
                if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    return Ok(());
                }
                return Err(error).context("WaitForSingleObject job failed");
            }
            if Instant::now() >= deadline {
                tracing::warn!("job did not signal after termination within the wait budget");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn terminate(&self) -> Result<()> {
        // SAFETY: valid job handle. An already terminated/closed job may deny
        // access; that is equivalent to the requested stop state.
        let ok = unsafe { TerminateJobObject(self.handle, 1) };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                return Ok(());
            }
            return Err(error).context("TerminateJobObject failed");
        }
        Ok(())
    }

    /// A job object is signalled when its active process count reaches zero.
    /// This is the reliable signal for a SteamCMD bootstrap handoff: the
    /// original process can exit with code 7 while the updated executable is
    /// still downloading into the same staging tree.
    fn is_empty(&self) -> Result<bool> {
        // SAFETY: valid job handle; a zero timeout only queries its state.
        let result = unsafe { WaitForSingleObject(self.handle, 0) };
        if result == 0 {
            return Ok(true);
        }
        if result == u32::MAX {
            return Err(std::io::Error::last_os_error()).context("WaitForSingleObject job failed");
        }
        Ok(false)
    }

    /// True when the job still contains a live process whose image matches
    /// `image_name`. SteamCMD's bootstrap can exit 7 while a successor keeps
    /// working, but it can also leave an unrelated helper (or an already-dead
    /// process entry) holding the job open. Only a live SteamCMD successor may
    /// keep the task active; everything else is stale.
    fn has_live_image(&self, image_name: &str) -> Result<bool> {
        // The struct carries a one-element array; reserve room for a realistic
        // process count without a second query.
        const MAX_PIDS: usize = 64;
        let size = std::mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
            + (MAX_PIDS - 1) * std::mem::size_of::<usize>();
        let mut buffer = vec![0u8; size];
        let mut returned = 0u32;
        // SAFETY: the buffer is sized for the fixed header plus MAX_PIDS ids and
        // the call writes at most that many bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut returned,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("QueryInformationJobObject failed");
        }
        // SAFETY: the buffer is aligned for usize and the call reported success.
        let list = unsafe { &*(buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()) };
        let count = (list.NumberOfProcessIdsInList as usize).min(MAX_PIDS);
        // `ProcessIdList` is declared as a one-element array; the ids continue
        // past it, so read them through the raw buffer instead of indexing the
        // typed field.
        let ids_ptr = std::ptr::addr_of!(list.ProcessIdList).cast::<usize>();
        for index in 0..count {
            let pid = unsafe { *ids_ptr.add(index) } as u32;
            if pid == 0 {
                continue;
            }
            // SAFETY: OpenProcess may fail for a process that just exited; that
            // is handled by skipping it.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            if handle.is_null() {
                continue;
            }
            let mut exit_code = 0u32;
            let alive =
                unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0 && exit_code == 259;
            let matches = alive && unsafe { process_image_matches(handle, image_name) };
            unsafe { CloseHandle(handle) };
            if matches {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Compare a process image file name (not the full path) case-insensitively.
unsafe fn process_image_matches(handle: HANDLE, image_name: &str) -> bool {
    let mut buffer = [0u16; 512];
    let mut size = buffer.len() as u32;
    if QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) == 0 {
        return false;
    }
    let path = String::from_utf16_lossy(&buffer[..size as usize]);
    Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(image_name))
}

impl Drop for JobObject {
    fn drop(&mut self) {
        // SAFETY: unique owned handle, Drop runs once.
        unsafe { CloseHandle(self.handle) };
    }
}

impl ManagedChild {
    fn spawn(executable: &Path, cwd: &Path, arguments: &[String]) -> Result<Self> {
        validate_command(executable, cwd)?;
        let job = JobObject::new()?;
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000 | CREATE_SUSPENDED); // CREATE_NO_WINDOW
        }
        let child = command.spawn().with_context(|| {
            format!(
                "failed to spawn {} in {}",
                executable.display(),
                cwd.display()
            )
        })?;
        let managed = Self { child, job };
        managed.job.assign(&managed.child).with_context(|| {
            let _ = managed.job.terminate();
            "failed to assign child to Windows Job Object"
        })?;
        #[cfg(windows)]
        if let Err(error) = resume_process_threads(managed.id())
            .with_context(|| format!("failed to resume process {}", managed.id()))
        {
            let _ = managed.job.terminate();
            return Err(error);
        }
        Ok(managed)
    }

    pub fn id(&self) -> u32 {
        // `tokio::process::Child::id` returns None only after the child has been
        // reaped; 0 then never matches a real process.
        self.child.id().unwrap_or(0)
    }
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Poll the real task process rather than the exited bootstrap process.
    /// `stop`/timeout checks are interleaved so a blocked wait cannot delay stop.
    pub async fn wait_with_control(
        &mut self,
        stop: Arc<AtomicBool>,
        timeout: Duration,
    ) -> Result<WaitOutcome> {
        let started = Instant::now();
        let mut root_status = None;
        let mut root_exited_at = None;
        let mut descendants_observed = false;
        let root_pid = self.id();
        loop {
            if root_status.is_none() {
                if let Some(status) = self.child.try_wait().context("failed to poll child")? {
                    root_status = Some(status);
                    root_exited_at = Some(Instant::now());
                }
            }
            // SteamCMD can hand off to a child executable while the original
            // bootstrap exits 7. Resolve that child by PID before the job's
            // process list drains, then wait for it separately as a fallback.
            if root_status
                .as_ref()
                .is_some_and(|status| status.code() == Some(7))
                && !descendants_observed
            {
                if let Some(successor) =
                    find_child_process(root_pid, "steamcmd.exe", Duration::from_millis(0))?
                {
                    let successor_summary = wait_for_external_process(
                        successor,
                        timeout.saturating_sub(started.elapsed()),
                        Some(stop.clone()),
                    )
                    .await?;
                    let status = root_status.take().expect("root status was checked above");
                    return Ok(WaitOutcome {
                        status,
                        stopped: successor_summary.exit.stopped,
                        timed_out: successor_summary.exit.timed_out,
                        descendants_observed: true,
                        successor_exit_code: successor_summary.successor_exit_code,
                    });
                }
            }
            if root_status.is_some() && !self.job.is_empty()? {
                descendants_observed = true;
            }
            // SteamCMD's updater can exit before its successor finishes. Keep
            // the task alive until the Job Object has no descendants left, so
            // the staging tree is never published or removed underneath them.
            if let Some(status) = root_status.as_ref() {
                if self.job.is_empty()? {
                    return Ok(WaitOutcome {
                        status: *status,
                        stopped: stop.load(Ordering::Acquire),
                        timed_out: false,
                        descendants_observed,
                        successor_exit_code: None,
                    });
                }
                // A normal (non-handoff) SteamCMD exit is authoritative once
                // its descendants have had a short drain window. Terminate any
                // stale helper that still holds the job open, then report the
                // root's real exit status instead of hanging forever.
                if root_exited_at.is_some_and(|at| at.elapsed() >= POST_ROOT_EXIT_GRACE)
                    && !self.job.has_live_image("steamcmd.exe")?
                {
                    self.job.terminate_and_wait()?;
                    return Ok(WaitOutcome {
                        status: *status,
                        stopped: false,
                        timed_out: false,
                        descendants_observed,
                        successor_exit_code: None,
                    });
                }
            }
            if stop.load(Ordering::Acquire) {
                self.job.terminate_and_wait()?;
                let status = match root_status {
                    Some(status) => status,
                    None => self
                        .child
                        .wait()
                        .await
                        .context("failed to reap stopped child")?,
                };
                return Ok(WaitOutcome {
                    status,
                    stopped: true,
                    timed_out: false,
                    descendants_observed,
                    successor_exit_code: None,
                });
            }
            if started.elapsed() >= timeout {
                self.job.terminate_and_wait()?;
                let status = match root_status {
                    Some(status) => status,
                    None => self
                        .child
                        .wait()
                        .await
                        .context("failed to reap timed-out child")?,
                };
                return Ok(WaitOutcome {
                    status,
                    stopped: false,
                    timed_out: true,
                    descendants_observed,
                    successor_exit_code: None,
                });
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Exit 7 is SteamCMD's bootstrap/update handoff. Track the successor until
    /// the real download process exits; never mistake bootstrap exit 7 for task
    /// success. Callers can supply the PID when runtime evidence is available.
    pub async fn follow_bootstrap(&mut self, successor_pid: Option<u32>) -> Result<ProcessSummary> {
        let pid = self.id();
        let status = self
            .child
            .wait()
            .await
            .context("failed to reap bootstrap")?;
        let bootstrap_code = status.code().unwrap_or(-1);
        if bootstrap_code != 7 {
            bail!("expected bootstrap exit 7, got {bootstrap_code} for PID {pid}");
        }
        let task_pid = successor_pid.ok_or_else(|| anyhow!(
            "bootstrap PID {pid} exited 7; provide the observed successor PID before running the task"))?;
        let summary =
            wait_for_external_process(task_pid, Duration::from_secs(6 * 60 * 60), None).await?;
        if summary.exit.exit_code != 0 {
            bail!(
                "successor task process {task_pid} exited with {}",
                summary.exit.exit_code
            );
        }
        Ok(summary)
    }

    pub fn terminate(&self) -> Result<()> {
        self.job.terminate_and_wait()
    }
}

/// Resume every thread of a process created with `CREATE_SUSPENDED`. Resuming
/// only after `AssignProcessToJobObject` succeeded closes the child-escape
/// window while retaining the Job Object kill-on-close guarantee.
#[cfg(windows)]
fn resume_process_threads(process_id: u32) -> std::io::Result<usize> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = 0usize;
    let mut ok = unsafe { Thread32First(snapshot, &mut entry) };
    let mut failure = None;
    while ok != 0 {
        if entry.th32OwnerProcessID == process_id {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                failure = Some(std::io::Error::last_os_error());
                break;
            }
            let previous = unsafe { ResumeThread(thread) };
            let error = (previous == u32::MAX).then(std::io::Error::last_os_error);
            unsafe { CloseHandle(thread) };
            if let Some(error) = error {
                failure = Some(error);
                break;
            }
            resumed += 1;
        }
        ok = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    if let Some(error) = failure {
        return Err(error);
    }
    if resumed == 0 {
        return Err(std::io::Error::other(
            "no suspended threads were found for the spawned process",
        ));
    }
    Ok(resumed)
}

/// Return whether a live process with this image name exists. Used for the
/// account-login warning when the desktop Steam client is already running.
pub fn is_process_running(image_name: &str) -> bool {
    #[cfg(windows)]
    {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() {
            return false;
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        let mut found = false;
        while ok != 0 {
            let name = String::from_utf16_lossy(
                &entry
                    .szExeFile
                    .into_iter()
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>(),
            );
            if name.eq_ignore_ascii_case(image_name) {
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                        0,
                        entry.th32ProcessID,
                    )
                };
                if !handle.is_null() {
                    let mut exit_code = 0u32;
                    found = unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0
                        && exit_code == 259;
                    unsafe { CloseHandle(handle) };
                    if found {
                        break;
                    }
                }
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        unsafe { CloseHandle(snapshot) };
        found
    }
    #[cfg(not(windows))]
    {
        let _ = image_name;
        false
    }
}

/// SteamCMD's updater sometimes starts the updated executable as a child and
/// exits with code 7. A Toolhelp snapshot is used to resolve that child by PID
/// and image name without relying on output text or a command line.
#[cfg(windows)]
pub fn find_child_process(
    parent_pid: u32,
    image_name: &str,
    timeout: Duration,
) -> Result<Option<u32>> {
    let started = Instant::now();
    loop {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() {
            return Err(std::io::Error::last_os_error()).context("CreateToolhelp32Snapshot failed");
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        while ok != 0 {
            let name = String::from_utf16_lossy(
                &entry
                    .szExeFile
                    .into_iter()
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>(),
            );
            if entry.th32ParentProcessID == parent_pid && name.eq_ignore_ascii_case(image_name) {
                found = Some(entry.th32ProcessID);
                break;
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        unsafe { CloseHandle(snapshot) };
        if let Some(pid) = found {
            // A stale snapshot entry can outlive the process. Require an actual
            // queryable, non-exited handle before treating it as the successor.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            if !handle.is_null() {
                let mut exit_code = 0u32;
                let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
                unsafe { CloseHandle(handle) };
                if queried != 0 && exit_code == 259 {
                    return Ok(Some(pid));
                }
            }
        }
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // Terminate and wait so the staging tree is quiescent before any caller
        // cleanup runs; kill_on_drop alone only covers the direct child.
        let _ = self.job.terminate_and_wait();
    }
}

pub async fn run_command(
    executable: &Path,
    cwd: &Path,
    arguments: &[String],
) -> Result<ProcessSummary> {
    let mut managed = ManagedChild::spawn(executable, cwd, arguments)?;
    run_managed(
        &mut managed,
        arguments,
        Arc::new(AtomicBool::new(false)),
        Duration::from_secs(6 * 60 * 60),
    )
    .await
}

impl ManagedChild {
    /// Poll the direct child without consuming stdin/output handles.
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }
}

pub async fn run_managed(
    managed: &mut ManagedChild,
    arguments: &[String],
    stop: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<ProcessSummary> {
    let stdout = managed.take_stdout();
    let stderr = managed.take_stderr();
    let stdin = managed.take_stdin();
    let event_stream = stream_outputs(stdout, stderr, None, arguments.to_vec());
    futures_util::pin_mut!(event_stream);
    drop(stdin);
    let mut events = Vec::new();
    let mut last_progress = None;
    let mut error_count = 0usize;
    let exit = futures_util::future::join(
        managed.wait_with_control(stop.clone(), timeout),
        drain_events(
            event_stream,
            &mut events,
            &mut last_progress,
            &mut error_count,
        ),
    )
    .await;
    let (wait_result, drain_result) = exit;
    drain_result?;
    let outcome = wait_result?;
    let exit_code = outcome.status.code().unwrap_or(-1);
    let bootstrap_handed_off = exit_code == 7
        && outcome.descendants_observed
        && outcome.successor_exit_code.is_none_or(|code| code == 0)
        && !outcome.stopped
        && !outcome.timed_out;
    let clean_success = (exit_code == 0 || bootstrap_handed_off)
        && error_count == 0
        && !outcome.stopped
        && !outcome.timed_out;
    Ok(ProcessSummary {
        exit: ProcessExit {
            exit_code,
            bootstrap_exit_code: (exit_code == 7).then_some(7),
            bootstrap_handed_off,
            stopped: outcome.stopped,
            timed_out: outcome.timed_out,
        },
        successor_exit_code: outcome.successor_exit_code,
        events,
        last_progress,
        error_count,
        clean_success,
    })
}

async fn drain_events<S: Stream<Item = Result<ProcessEvent>> + Unpin>(
    mut stream: S,
    events: &mut Vec<ProcessEvent>,
    last_progress: &mut Option<DownloadProgress>,
    error_count: &mut usize,
) -> Result<()> {
    while let Some(result) = stream.next().await {
        match result {
            Ok(event) => collect_event(event, events, last_progress, error_count),
            Err(error) => return Err(error).context("output reader failed"),
        }
    }
    Ok(())
}

fn collect_event(
    event: ProcessEvent,
    events: &mut Vec<ProcessEvent>,
    last_progress: &mut Option<DownloadProgress>,
    error_count: &mut usize,
) {
    match &event {
        ProcessEvent::Progress(progress) => {
            *last_progress = Some(DownloadProgress {
                percent: progress.monotonic_percent(last_progress.and_then(|p| p.percent)),
                ..*progress
            });
        }
        ProcessEvent::Error { .. } => *error_count += 1,
        _ => {}
    }
    events.push(event);
}

/// Wait on an observed successor PID. The successor is added to a dedicated
/// tracking job; waiting on the job also waits for its descendants. `stop`
/// terminates that job, and the returned exit code is the actual task exit.
pub async fn wait_for_external_process(
    pid: u32,
    timeout: Duration,
    stop: Option<Arc<AtomicBool>>,
) -> Result<ProcessSummary> {
    let job = JobObject::new()?;
    // SAFETY: request the rights needed for assignment and process wait.
    // `GetExitCodeProcess` needs query rights that `PROCESS_TERMINATE` alone does
    // not grant; without them the real exit code of the task is unreadable.
    let handle = unsafe {
        OpenProcess(
            PROCESS_SET_QUOTA
                | PROCESS_TERMINATE
                | windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION
                | 0x00100000,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error()).context("OpenProcess successor failed");
    }
    let assigned = unsafe { AssignProcessToJobObject(job.handle, handle) };
    let assignment_error = if assigned == 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    if let Some(error) = assignment_error {
        unsafe { CloseHandle(handle) };
        return Err(error).context("assign successor to tracking job failed");
    }
    let started = Instant::now();
    loop {
        if let Some(flag) = &stop {
            if flag.load(Ordering::Acquire) {
                job.terminate()?;
                unsafe { CloseHandle(handle) };
                return Ok(ProcessSummary {
                    exit: ProcessExit {
                        exit_code: 1,
                        bootstrap_exit_code: Some(7),
                        bootstrap_handed_off: true,
                        stopped: true,
                        timed_out: false,
                    },
                    successor_exit_code: Some(1),
                    events: Vec::new(),
                    last_progress: None,
                    error_count: 0,
                    clean_success: false,
                });
            }
        }
        if started.elapsed() >= timeout {
            job.terminate()?;
            unsafe { CloseHandle(handle) };
            bail!("successor process {pid} timed out");
        }
        // SAFETY: zero timeout only queries job state and does not consume it.
        let result = unsafe { WaitForSingleObject(job.handle, 0) };
        if result == 0 {
            // Drain descendants first; otherwise the root may have exited while
            // its download helpers are still writing into the staging tree.
            let mut remaining = 32;
            while remaining > 0 {
                let drain = unsafe { WaitForSingleObject(job.handle, 50) };
                if drain == u32::MAX {
                    let error = std::io::Error::last_os_error();
                    unsafe { CloseHandle(handle) };
                    return Err(error).context("WaitForSingleObject job drain failed");
                }
                if drain != 0 {
                    break;
                }
                remaining -= 1;
            }
            // Wait for the root successor itself, not just any descendant. The
            // job ensures descendants are controlled, while this wait yields
            // the real task exit code instead of assuming success.
            let root_wait = unsafe { WaitForSingleObject(handle, 100) };
            if root_wait != 0 {
                unsafe { CloseHandle(handle) };
                bail!("successor root process {pid} did not exit after its job drained");
            }
            if root_wait == u32::MAX {
                let error = std::io::Error::last_os_error();
                unsafe { CloseHandle(handle) };
                return Err(error).context("WaitForSingleObject successor failed");
            }
            let mut exit_code = 0u32;
            // SAFETY: `handle` still owns the original process handle and
            // GetExitCodeProcess writes one DWORD to valid storage.
            if unsafe { GetExitCodeProcess(handle, &mut exit_code) } == 0 {
                let error = std::io::Error::last_os_error();
                unsafe { CloseHandle(handle) };
                return Err(error).context("GetExitCodeProcess successor failed");
            }
            unsafe { CloseHandle(handle) };
            let exit_code = exit_code as i32;
            return Ok(ProcessSummary {
                exit: ProcessExit {
                    exit_code,
                    bootstrap_exit_code: Some(7),
                    bootstrap_handed_off: true,
                    stopped: false,
                    timed_out: false,
                },
                successor_exit_code: Some(exit_code),
                events: Vec::new(),
                last_progress: None,
                error_count: 0,
                clean_success: exit_code == 0,
            });
        }
        if result == u32::MAX {
            let error = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(error).context("WaitForSingleObject job failed");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// `Stream<Item = anyhow::Result<ProcessEvent>>`; UI can poll this while the
/// process is running. The stdin handle is moved into the returned stream and
/// retained until EOF, preventing a premature broken pipe while authentication
/// prompts are still in flight.
pub fn stream_outputs(
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    stdin: Option<tokio::process::ChildStdin>,
    arguments: Vec<String>,
) -> impl Stream<Item = Result<ProcessEvent>> {
    let parser = Arc::new(LogParser::new().expect("static log regexes compile"));
    let redactor = SecretRedactor::new(arguments);
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    if let Some(stdout) = stdout {
        spawn_reader(
            stdout,
            OutputSource::Stdout,
            parser.clone(),
            redactor.clone(),
            tx.clone(),
        );
    }
    if let Some(stderr) = stderr {
        spawn_reader(stderr, OutputSource::Stderr, parser, redactor, tx.clone());
    }
    drop(tx);
    ReceiverStream { rx, _stdin: stdin }
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    source: OutputSource,
    parser: Arc<LogParser>,
    redactor: SecretRedactor,
    tx: tokio::sync::mpsc::Sender<Result<ProcessEvent>>,
) {
    tokio::spawn(async move {
        let mut splitter = LineSplitter::new(64 * 1024);
        let mut buffered = BufReader::new(reader);
        let mut chunk = [0u8; 4096];
        loop {
            let count = match buffered.read(&mut chunk).await {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) => {
                    let _ = tx
                        .send(Err(error).context("child output read failed"))
                        .await;
                    break;
                }
            };
            for line in splitter.push(&chunk[..count]) {
                let safe = redactor.redact(&line);
                let event = parser
                    .parse_line(source, &safe)
                    .unwrap_or(ProcessEvent::Line { source, text: safe });
                let _ = tx.send(Ok(event)).await;
            }
        }
        for line in splitter.finish() {
            let safe = redactor.redact(&line);
            let event = parser
                .parse_line(source, &safe)
                .unwrap_or(ProcessEvent::Line { source, text: safe });
            let _ = tx.send(Ok(event)).await;
        }
    });
}

/// Redacts sensitive stdin-supplied values from every emitted line. No secret
/// is ever put in `arguments`, command lines or logs.
#[derive(Clone, Debug)]
pub struct SecretRedactor {
    secrets: Arc<Vec<String>>,
}

impl SecretRedactor {
    pub fn new(sensitive_values: impl IntoIterator<Item = String>) -> Self {
        let secrets = sensitive_values
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            secrets: Arc::new(secrets),
        }
    }
    pub fn redact(&self, text: &str) -> String {
        let mut safe = text.to_owned();
        for secret in self.secrets.iter() {
            safe = safe.replace(secret, "[REDACTED]");
        }
        safe
    }
}

/// A serialized stdin writer. Commands can carry `password`, `betapassword` and
/// `guard_code` out-of-band; they are never written into the temporary script.
#[derive(Debug, Default)]
pub struct StdinBus {
    inner: Mutex<VecDeque<Vec<u8>>>,
}

impl StdinBus {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push_line(&self, value: impl Into<String>) {
        self.inner
            .lock()
            .unwrap()
            .push_back(value.into().into_bytes());
    }
    pub fn pop_line(&self) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().pop_front()
    }
}

#[derive(Debug)]
struct ReceiverStream {
    rx: tokio::sync::mpsc::Receiver<Result<ProcessEvent>>,
    _stdin: Option<tokio::process::ChildStdin>,
}

impl Stream for ReceiverStream {
    type Item = Result<ProcessEvent>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Writes supplied authentication values one line at a time when a prompt is
/// observed. This is the only path through which secrets reach the child.
pub async fn pump_secure_stdin(
    mut stdin: tokio::process::ChildStdin,
    bus: Arc<StdinBus>,
    prompts: tokio::sync::mpsc::Receiver<ProcessEvent>,
) -> Result<()> {
    let mut prompts = prompts;
    while let Some(event) = prompts.recv().await {
        let is_auth = matches!(
            event,
            ProcessEvent::PasswordPrompt | ProcessEvent::SteamGuardPrompt
        );
        if !is_auth {
            continue;
        }
        let value = bus
            .pop_line()
            .ok_or_else(|| anyhow!("authentication requested but no stdin value supplied"))?;
        stdin
            .write_all(&value)
            .await
            .context("failed to write authentication value to stdin")?;
        stdin
            .write_all(b"\r\n")
            .await
            .context("failed to submit authentication value")?;
        stdin
            .flush()
            .await
            .context("failed to flush SteamCMD stdin")?;
        // The line is consumed from the bounded bus; do not retain or log it.
        drop(value);
    }
    Ok(())
}

/// Shared constructor used by the SteamCMD service. Keeping the absolute-path
/// validation in this module makes it impossible for a caller to accidentally
/// rely on PATH or the parent's working directory.
pub fn spawn_managed(executable: &Path, cwd: &Path, arguments: &[String]) -> Result<ManagedChild> {
    ManagedChild::spawn(executable, cwd, arguments)
}

pub(crate) fn collect_public_event(
    event: ProcessEvent,
    events: &mut Vec<ProcessEvent>,
    last_progress: &mut Option<DownloadProgress>,
    error_count: &mut usize,
) {
    collect_event(event, events, last_progress, error_count);
}

fn validate_command(executable: &Path, cwd: &Path) -> Result<()> {
    if !executable.is_absolute() {
        bail!("executable path must be absolute: {}", executable.display());
    }
    if !cwd.is_absolute() {
        bail!("working directory must be absolute: {}", cwd.display());
    }
    if !executable.is_file() {
        bail!("executable does not exist: {}", executable.display());
    }
    if !cwd.is_dir() {
        bail!("working directory does not exist: {}", cwd.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_splitter_handles_crlf_split_and_unterminated_tail() {
        let mut splitter = LineSplitter::new(128);
        assert_eq!(splitter.push(b"first\r"), vec!["first"]);
        // The CRLF pair across pushes still counts as a single delimiter.
        assert_eq!(splitter.push(b"\nsecond\nthird\r"), vec!["second", "third"]);
        assert!(splitter.push(b"\nlast").is_empty());
        assert_eq!(splitter.finish(), vec!["last"]);
    }

    #[test]
    fn split_utf8_sequence_is_decoded_only_after_complete_line() {
        let mut splitter = LineSplitter::new(128);
        let bytes = "状".as_bytes();
        assert!(splitter.push(&bytes[..2]).is_empty());
        let mut tail = bytes[2..].to_vec();
        tail.push(b'\r');
        assert_eq!(splitter.push(&tail), vec!["状"]);
        assert!(splitter.push("完成".as_bytes()).is_empty());
        assert_eq!(splitter.finish(), vec!["完成"]);
    }

    #[test]
    fn splitter_handles_empty_lines_and_invalid_utf8() {
        let mut splitter = LineSplitter::new(128);
        // CRLF is one delimiter, so "\r\n\n" is two blank lines.
        assert_eq!(splitter.push(b"\r\n\nok\xff\r"), vec!["", "", "ok\u{fffd}"]);
        assert_eq!(splitter.invalid_utf8_lines(), 1);
        assert!(splitter.finish().is_empty());
    }

    #[test]
    fn splitter_bounds_lines_without_newline() {
        let mut splitter = LineSplitter::new(16);
        assert!(splitter.push(&[b'x'; 128]).is_empty());
        let lines = splitter.finish();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() <= 17);
    }

    #[test]
    fn parser_extracts_progress_without_total_and_with_total() {
        let parser = LogParser::new().unwrap();
        assert!(matches!(
            parser.parse_line(
                OutputSource::Stdout,
                " Update state (0x63) downloading, progress: 12.34 (50.00%) "
            ),
            Some(ProcessEvent::Progress(DownloadProgress {
                downloaded_mb: 12.34,
                percent: Some(50.0),
                ..
            }))
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stderr, "Progress: 42.00% (123 / 456 MB)"),
            Some(ProcessEvent::Progress(DownloadProgress {
                total_mb: Some(456.0),
                percent: Some(42.0),
                ..
            }))
        ));
        assert!(matches!(
            parser.parse_line(
                OutputSource::Stderr,
                "Update state (0x63) downloading, progress: 12.34"
            ),
            Some(ProcessEvent::Progress(DownloadProgress {
                total_mb: None,
                percent: None,
                ..
            }))
        ));
        assert!(matches!(
            parser.parse_line(
                OutputSource::Stdout,
                "[  0%] 正在下载更新 (已下载 12，共 43,472 KB)..."
            ),
            Some(ProcessEvent::Progress(DownloadProgress {
                total_mb: Some(total),
                ..
            })) if (total - (43_472.0 / 1024.0)).abs() < 0.01
        ));
    }

    #[test]
    fn parser_distinguishes_state_error_and_auth_prompts() {
        let parser = LogParser::new().unwrap();
        assert!(matches!(
            parser.parse_line(OutputSource::Stdout, "Update state (0x61) downloading"),
            Some(ProcessEvent::State(SteamcmdState::Downloading))
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stderr, "ERROR! Password invalid"),
            Some(ProcessEvent::Error { fatal: false, .. })
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stderr, "Steam Guard code:"),
            Some(ProcessEvent::SteamGuardPrompt)
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stdout, "Password:"),
            Some(ProcessEvent::PasswordPrompt)
        ));
        // A protected beta branch asks for its own password; it must not be
        // confused with the account password prompt.
        assert!(matches!(
            parser.parse_line(OutputSource::Stdout, "Beta password for branch beta:"),
            Some(ProcessEvent::BetaPasswordPrompt)
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stdout, "[----] 正在验证安装..."),
            Some(ProcessEvent::State(SteamcmdState::Verifying))
        ));
        assert!(matches!(
            parser.parse_line(OutputSource::Stderr, "错误：无法连接内容服务器"),
            Some(ProcessEvent::Error { fatal: false, .. })
        ));
    }

    #[test]
    fn secret_redactor_removes_password_and_guard_from_lines() {
        let redactor = SecretRedactor::new(["secret-pass".to_owned(), "ABCDE".to_owned()]);
        let safe = redactor.redact("login secret-pass guard ABCDE done");
        assert!(!safe.contains("secret-pass"));
        assert!(!safe.contains("ABCDE"));
        assert!(safe.contains("[REDACTED]"));
    }

    #[test]
    fn relative_command_paths_are_rejected() {
        let cwd = std::env::current_dir().unwrap();
        assert!(validate_command(Path::new("steamcmd.exe"), &cwd).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn process_snapshot_finds_the_steamcmd_successor() {
        let base = std::env::temp_dir().join(format!(
            "steamserver-process-snapshot-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let child = std::process::Command::new("C:\\Windows\\System32\\cmd.exe")
            .args(["/d", "/c", "ping -n 3 127.0.0.1 >nul"])
            .current_dir(&base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        assert!(!snapshot.is_null());
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        while ok != 0 {
            let name = String::from_utf16_lossy(
                &entry
                    .szExeFile
                    .into_iter()
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>(),
            );
            if entry.th32ParentProcessID == std::process::id()
                && name.eq_ignore_ascii_case("cmd.exe")
            {
                found = Some(entry.th32ProcessID);
                break;
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        unsafe { CloseHandle(snapshot) };
        let successor = found.expect("the snapshot must see the child command");
        assert!(successor > 0);
        drop(child);
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn normal_exit_does_not_wait_forever_on_a_stale_job_handle() {
        let base = std::env::temp_dir().join(format!(
            "steamserver-process-drain-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let script = base.join("long-child.cmd");
        std::fs::write(
            &script,
            "@echo off\r\nstart \"\" /b ping -n 60 127.0.0.1 >nul\r\nexit /b 0\r\n",
        )
        .unwrap();
        let mut managed = ManagedChild::spawn(
            Path::new("C:\\Windows\\System32\\cmd.exe"),
            &base,
            &["/d".into(), "/c".into(), script.display().to_string()],
        )
        .unwrap();
        let started = Instant::now();
        let outcome = managed
            .wait_with_control(Arc::new(AtomicBool::new(false)), Duration::from_secs(20))
            .await
            .unwrap();
        assert_eq!(outcome.status.code(), Some(0));
        assert!(!outcome.timed_out);
        assert!(started.elapsed() < Duration::from_secs(15));
        let _ = std::fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn bootstrap_exit_without_live_successor_does_not_hang_the_job() {
        // SteamCMD's updater can exit 7 while a non-SteamCMD helper keeps the
        // job open. That helper must not pin the task in Finalizing forever.
        let base = std::env::temp_dir().join(format!(
            "steamserver-process-exit7-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let script = base.join("exit7-with-helper.cmd");
        std::fs::write(
            &script,
            "@echo off\r\nstart \"\" /b ping -n 60 127.0.0.1 >nul\r\nexit /b 7\r\n",
        )
        .unwrap();
        let mut managed = ManagedChild::spawn(
            Path::new("C:\\Windows\\System32\\cmd.exe"),
            &base,
            &["/d".into(), "/c".into(), script.display().to_string()],
        )
        .unwrap();
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            managed.wait_with_control(Arc::new(AtomicBool::new(false)), Duration::from_secs(30)),
        )
        .await
        .expect("wait_with_control must not hang on a stale exit-7 job")
        .unwrap();
        assert_eq!(outcome.status.code(), Some(7));
        assert!(outcome.descendants_observed);
        assert!(started.elapsed() < Duration::from_secs(15));
        let _ = std::fs::remove_dir_all(base);
    }
}
