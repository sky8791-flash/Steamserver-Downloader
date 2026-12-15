#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use steamserver_downloader::updater::{self, HelperCommand};

#[cfg(windows)]
struct SingleInstance {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: this guard owns the handle returned by CreateMutexW.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
enum InstanceState {
    Primary(SingleInstance),
    AlreadyRunning,
    Unavailable,
}

#[cfg(windows)]
fn acquire_single_instance() -> InstanceState {
    use std::hash::{Hash, Hasher};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // Keep independent portable copies independent, while a second launch of
    // the same executable focuses the window owned by that copy.
    let executable = std::env::current_exe().unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    executable.hash(&mut hasher);
    let mutex_name = format!("Local\\Steamserver-Downloader.UI.{:016x}", hasher.finish());
    let name: Vec<u16> = std::ffi::OsStr::new(&mutex_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: the name is NUL terminated and no security descriptor is needed.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return InstanceState::Unavailable;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // The guard must not keep the object alive after we decide to exit.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(handle);
        }
        return InstanceState::AlreadyRunning;
    }
    InstanceState::Primary(SingleInstance { handle })
}

#[cfg(windows)]
fn focus_existing_instance() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindowAsync, SW_RESTORE,
    };

    let title: Vec<u16> = std::ffi::OsStr::new("Steamserver Downloader")
        .encode_wide()
        .chain(Some(0))
        .collect();
    // The existing process may still be creating its first window. Give it a
    // short bounded window before this duplicate exits.
    for _ in 0..30 {
        // SAFETY: both pointers are NUL-terminated or null as documented.
        let window = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
        if !window.is_null() {
            unsafe {
                ShowWindowAsync(window, SW_RESTORE);
                SetForegroundWindow(window);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(not(windows))]
enum InstanceState {
    Primary(()),
    AlreadyRunning,
    Unavailable,
}

#[cfg(not(windows))]
fn acquire_single_instance() -> InstanceState {
    InstanceState::Primary(())
}

/// The updater helper shares this executable. Its CLI must be dispatched before
/// any GUI work: the helper waits for this process to exit, replaces the EXE and
/// then launches the new build, so creating a window here would deadlock it.
fn run_updater_command() -> Option<i32> {
    let arguments: Vec<String> = std::env::args().collect();
    let command = match updater::parse_cli(&arguments) {
        Ok(Some(command)) => command,
        Ok(None) => return None,
        Err(error) => {
            eprintln!("updater argument error: {error}");
            return Some(2);
        }
    };
    if matches!(command, HelperCommand::Help) {
        println!("{}", updater::HELP_TEXT);
        return Some(0);
    }
    let result = match command {
        HelperCommand::Run(arguments) => updater::run_helper(arguments),
        HelperCommand::MarkReady { session_path } => updater::mark_ready(&session_path),
        HelperCommand::Rollback { session_path } => updater::rollback(&session_path),
        HelperCommand::Help => unreachable!("handled before dispatch"),
    };
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("updater failed: {error}");
            1
        }
    })
}

fn main() {
    if let Some(code) = run_updater_command() {
        std::process::exit(code);
    }
    let _instance = match acquire_single_instance() {
        InstanceState::Primary(guard) => Some(guard),
        InstanceState::AlreadyRunning => {
            #[cfg(windows)]
            focus_existing_instance();
            return;
        }
        InstanceState::Unavailable => {
            eprintln!("warning: the single-instance guard could not be created");
            None
        }
    };
    if let Err(error) = steamserver_downloader::app::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
