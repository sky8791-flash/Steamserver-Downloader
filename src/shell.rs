//! Windows shell integration: open a folder, reveal a file, pick a path.
//!
//! Every entry point here talks to the shell (`ShellExecuteEx`) or to an
//! in-process common dialog. Nothing spawns `explorer.exe` with
//! `CreateProcess`: a process created that way has to initialise the whole
//! shell stack itself, and when that fails Windows raises a modal
//! `explorer.exe - Application Error (0xc0000142)` over the caller's window for
//! what should have been a harmless button click. The shell-mediated call
//! either completes the request through the shell that is already running or
//! returns a plain error code that the UI can show as an in-app notice.
//!
//! `ShellExecuteEx` needs the shell that is already running: for a folder it
//! hands the request to `explorer.exe` over DDE/COM. A caller that cannot reach
//! that shell - a sandboxed or otherwise restricted token, a job object with UI
//! restrictions, another session, another user - gets
//! `ERROR_ACCESS_DENIED (5)` instead of a window. Nothing about the path or the
//! ACLs is wrong in that case, so the error text carries the process context
//! (see [`context`]) and every file open falls back to a handler that does not
//! need the shell at all.

#[cfg(windows)]
mod imp {
    use std::ffi::{c_void, OsStr, OsString};
    use std::fmt;
    use std::mem::{size_of, transmute_copy, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    use anyhow::{anyhow, Result};
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{CloseHandle, HWND};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };
    use windows_sys::Win32::UI::Shell::{
        ILCreateFromPathW, ILFree, SHBrowseForFolderW, SHCreateItemFromParsingName,
        SHGetPathFromIDListW, SHOpenFolderAndSelectItems, ShellExecuteExW, BIF_EDITBOX,
        BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SEE_MASK_FLAG_NO_UI,
        SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetShellWindow;

    /// `CF_UNICODETEXT` from `winuser.h`; `windows-sys` exposes it only through
    /// the `Win32_System_Ole` feature, which this crate does not enable.
    const CF_UNICODETEXT: u32 = 13;

    /// `CLSID_FileOpenDialog`
    const CLSID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xDC1C5A9C_E88A_4DDE_A5A1_60F82A20AEF7);
    /// `IID_IFileOpenDialog`
    const IID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xD57C7288_D4AD_4768_BE02_9D969532D960);
    /// `IID_IShellItem`
    const IID_SHELL_ITEM: GUID = GUID::from_u128(0x43826D1E_E718_42EE_BC55_A1E261C37BFE);

    const FOS_PICKFOLDERS: u32 = 0x20;
    const FOS_FORCEFILESYSTEM: u32 = 0x40;
    const FOS_NOCHANGEDIR: u32 = 0x8;
    const FOS_PATHMUSTEXIST: u32 = 0x800;
    const FOS_FILEMUSTEXIST: u32 = 0x1000;
    const SIGDN_FILESYSPATH: u32 = 0x8005_8000;
    const SW_SHOWNORMAL: i32 = 1;

    fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain(Some(0)).collect()
    }

    fn from_wide(pointer: *const u16) -> Option<PathBuf> {
        if pointer.is_null() {
            return None;
        }
        // SAFETY: the shell returns a NUL terminated UTF-16 string that stays
        // readable until the caller frees it.
        let mut length = 0usize;
        while unsafe { *pointer.add(length) } != 0 {
            length += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(pointer, length) };
        Some(PathBuf::from(OsString::from_wide(slice)))
    }

    /// The facts that decide whether the shell will accept a request at all.
    ///
    /// `ShellExecuteEx` succeeds against the shell of the *interactive session*.
    /// A process that lives in a restricted token or a job object with UI
    /// restrictions, in another session, or under another user gets
    /// `ERROR_ACCESS_DENIED` for a path that is perfectly readable, so the
    /// failure message has to carry these values or the next reader has to guess
    /// between "wrong path", "wrong ACL" and "wrong host".
    #[derive(Debug, Clone, Copy)]
    pub struct Context {
        pub session: u32,
        /// Member of a job object: sandbox and service hosts use one, and its UI
        /// restrictions block the DDE conversation the shell needs.
        pub in_job: bool,
        /// `medium`, `low`, `high`, ... - a lower label than the shell cannot
        /// drive it.
        pub integrity: &'static str,
        /// Whether this session has a shell window (`Progman`) to talk to.
        pub shell_window: bool,
    }

    impl fmt::Display for Context {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "session={} in_job={} integrity={} shell_window={}",
                self.session,
                self.in_job,
                self.integrity,
                if self.shell_window { "yes" } else { "no" }
            )
        }
    }

    fn current_session() -> u32 {
        let mut session = 0u32;
        // SAFETY: out pointer to a live local.
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        session
    }

    fn in_any_job() -> bool {
        let mut member = 0i32;
        // SAFETY: both handles are the documented "this process / any job" form.
        unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut member) };
        member != 0
    }

    fn integrity_label() -> &'static str {
        // SAFETY: the token is opened for query only and closed below; the buffer
        // is larger than `TOKEN_MANDATORY_LABEL` plus any integrity SID.
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return "unknown";
            }
            let mut buffer = [0u64; 16];
            let mut returned = 0u32;
            let queried = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buffer.as_mut_ptr() as *mut c_void,
                (buffer.len() * size_of::<u64>()) as u32,
                &mut returned,
            );
            CloseHandle(token);
            if queried == 0 {
                return "unknown";
            }
            let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            if label.Label.Sid.is_null() {
                return "unknown";
            }
            let count = *GetSidSubAuthorityCount(label.Label.Sid);
            if count == 0 {
                return "unknown";
            }
            match *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32) {
                0x0000..=0x0FFF => "untrusted",
                0x1000..=0x1FFF => "low",
                0x2000..=0x2FFF => "medium",
                0x3000..=0x3FFF => "high",
                _ => "system",
            }
        }
    }

    /// A snapshot of the caller's shell-relevant context, for log lines and
    /// error notices.
    pub fn context() -> Context {
        Context {
            session: current_session(),
            in_job: in_any_job(),
            integrity: integrity_label(),
            // SAFETY: no arguments, returns the desktop window or null.
            shell_window: unsafe { !GetShellWindow().is_null() },
        }
    }

    /// Put plain text on the clipboard.
    ///
    /// The last resort when the shell refuses to open anything: the operator can
    /// paste the log path into an editor that is already open. Best effort - a
    /// restricted session refuses the clipboard as well and the caller falls back
    /// to printing the path.
    pub fn copy_text(text: &str) -> bool {
        let data: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let bytes = data.len() * size_of::<u16>();
        // SAFETY: the clipboard is opened and closed in this block, the global
        // block is owned by the clipboard after `SetClipboardData` succeeds and
        // freed by us when it does not.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return false;
            }
            let mut transferred = false;
            if EmptyClipboard() != 0 {
                let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
                if !handle.is_null() {
                    let target = GlobalLock(handle);
                    if !target.is_null() {
                        std::ptr::copy_nonoverlapping(
                            data.as_ptr() as *const u8,
                            target as *mut u8,
                            bytes,
                        );
                        GlobalUnlock(handle);
                        transferred = !SetClipboardData(CF_UNICODETEXT, handle).is_null();
                    }
                }
            }
            CloseClipboard();
            transferred
        }
    }

    /// Open a file with `notepad.exe` directly, without the shell.
    ///
    /// `ShellExecuteEx` needs the interactive shell; `CreateProcess` needs
    /// nothing but the file to be readable. Notepad is present on every Windows
    /// install and shows the log without touching any shell verb, so a refused
    /// shell no longer leaves the operator without a way to read the log.
    fn open_with_notepad(path: &Path) -> Result<()> {
        std::process::Command::new("notepad.exe")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_child| ())
            .map_err(|error| anyhow!("无法启动 notepad.exe（{error}）"))
    }

    /// `ShellExecuteEx` with an explicit verb.
    ///
    /// `SEE_MASK_FLAG_NO_UI` keeps the shell from drawing its own error dialog:
    /// a failure has to surface as an application notice that the operator can
    /// attribute to the button they just pressed.
    fn shell_execute(path: &Path, verb: &str) -> Result<()> {
        let verb = wide(verb);
        let file = wide(path.as_os_str());
        // SAFETY: the structure is zero-initialised, `cbSize` is correct, and
        // every pointer below outlives the call.
        unsafe {
            let mut info: SHELLEXECUTEINFOW = zeroed();
            info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_FLAG_NO_UI | SEE_MASK_INVOKEIDLIST;
            info.lpVerb = verb.as_ptr();
            info.lpFile = file.as_ptr();
            info.nShow = SW_SHOWNORMAL;
            if ShellExecuteExW(&mut info) == 0 {
                let error = std::io::Error::last_os_error();
                // The caller already knows which button it pressed and logs the
                // full path; the notice line stays readable without it, but the
                // context is what tells a refused shell apart from a bad path.
                return Err(anyhow!("系统外壳拒绝了打开请求（{error}）[{}]", context()));
            }
            if !info.hProcess.is_null() {
                CloseHandle(info.hProcess);
            }
        }
        Ok(())
    }

    /// Open a folder in the shell's file browser.
    pub fn open_folder(path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(anyhow!("目录不存在：{}", path.display()));
        }
        shell_execute(path, "open")
    }

    /// Open a file with its default handler, or a folder in the shell.
    ///
    /// A refused shell falls back to notepad, which reaches the log even when the
    /// session has no reachable shell at all.
    pub fn open_file(path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(anyhow!("文件不存在：{}", path.display()));
        }
        match shell_execute(path, "open") {
            Ok(()) => Ok(()),
            Err(refused) => {
                tracing::warn!(
                    path = %path.display(),
                    %refused,
                    "the shell refused the file; trying notepad"
                );
                open_with_notepad(path).map_err(|_| refused)
            }
        }
    }

    /// Show a file inside its folder with the file selected. Falls back to
    /// opening the containing folder when the shell refuses the selection.
    pub fn reveal_path(path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let folder = parent.unwrap_or(path);
        if path.is_file() {
            // SAFETY: the PIDL is allocated and freed by the shell API pair.
            unsafe {
                let pidl = ILCreateFromPathW(wide(path.as_os_str()).as_ptr());
                if !pidl.is_null() {
                    let result = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                    ILFree(pidl);
                    if result >= 0 {
                        return Ok(());
                    }
                }
            }
        }
        if !folder.exists() {
            return Err(anyhow!("目录不存在：{}", folder.display()));
        }
        open_folder(folder)
    }

    // ------------------------------------------------------------------- COM
    //
    // windows-sys projects no COM interfaces, only the flat API, so the
    // `IFileOpenDialog` vtable is walked by slot index. The indexes are fixed by
    // `shobjidl_core.h`: IUnknown 0..=2, IModalWindow::Show 3,
    // IFileDialog::SetOptions 9, GetOptions 10, SetFolder 12, SetTitle 17,
    // GetResult 20; IShellItem::GetDisplayName is slot 5.

    type ShowFn = unsafe extern "system" fn(*mut c_void, HWND) -> i32;
    type SetOptionsFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;
    type GetOptionsFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
    type SetFolderFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    type SetTitleFn = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
    type GetResultFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
    type GetDisplayNameFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

    /// SAFETY: `this` must be a live COM object whose vtable holds at least
    /// `index + 1` entries and the entry must have the exact signature `T`.
    unsafe fn slot<T: Copy>(this: *mut c_void, index: usize) -> T {
        let vtable = *(this as *const *const *const c_void);
        let function = *vtable.add(index);
        transmute_copy::<*const c_void, T>(&function)
    }

    unsafe fn release_com(this: *mut c_void) {
        if this.is_null() {
            return;
        }
        let release: ReleaseFn = slot(this, 2);
        release(this);
    }

    struct Dialog(*mut c_void);

    impl Drop for Dialog {
        fn drop(&mut self) {
            // SAFETY: owned interface reference, released exactly once.
            unsafe { release_com(self.0) };
        }
    }

    struct ShellItem(*mut c_void);

    impl Drop for ShellItem {
        fn drop(&mut self) {
            // SAFETY: owned interface reference, released exactly once.
            unsafe { release_com(self.0) };
        }
    }

    fn create_dialog() -> Option<Dialog> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: valid CLSID/IID, null outer unknown, out pointer for the item.
        let result = unsafe {
            CoCreateInstance(
                &CLSID_FILE_OPEN_DIALOG,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_FILE_OPEN_DIALOG,
                &mut raw,
            )
        };
        if result < 0 || raw.is_null() {
            tracing::warn!(code = result, "the common file dialog is unavailable");
            return None;
        }
        Some(Dialog(raw))
    }

    fn configure(dialog: &Dialog, folder: bool, title: &str, initial: Option<&Path>) {
        let raw = dialog.0;
        // SAFETY: `raw` is a live IFileOpenDialog for the whole block.
        unsafe {
            let get_options: GetOptionsFn = slot(raw, 10);
            let set_options: SetOptionsFn = slot(raw, 9);
            let mut options = 0u32;
            if get_options(raw, &mut options) >= 0 {
                let mut flags = options | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
                flags |= if folder {
                    FOS_PICKFOLDERS
                } else {
                    FOS_FILEMUSTEXIST
                };
                set_options(raw, flags);
            }
            if !title.is_empty() {
                let label = wide(title);
                let set_title: SetTitleFn = slot(raw, 17);
                set_title(raw, label.as_ptr());
            }
            if let Some(initial) = initial {
                // The starting folder is best-effort: a path the shell cannot
                // parse must not stop the dialog from opening.
                let mut item: *mut c_void = std::ptr::null_mut();
                let parsed = SHCreateItemFromParsingName(
                    wide(initial.as_os_str()).as_ptr(),
                    std::ptr::null_mut(),
                    &IID_SHELL_ITEM,
                    &mut item,
                );
                if parsed >= 0 && !item.is_null() {
                    let item = ShellItem(item);
                    let set_folder: SetFolderFn = slot(raw, 12);
                    set_folder(raw, item.0);
                }
            }
        }
    }

    fn run_dialog(dialog: &Dialog) -> Option<PathBuf> {
        let raw = dialog.0;
        // SAFETY: `raw` stays live across the blocking call; `Show` returns a
        // failure HRESULT when the operator cancels.
        unsafe {
            let show: ShowFn = slot(raw, 3);
            if show(raw, std::ptr::null_mut()) < 0 {
                return None;
            }
            let get_result: GetResultFn = slot(raw, 20);
            let mut item: *mut c_void = std::ptr::null_mut();
            if get_result(raw, &mut item) < 0 || item.is_null() {
                return None;
            }
            let item = ShellItem(item);
            let get_display_name: GetDisplayNameFn = slot(item.0, 5);
            let mut text: *mut u16 = std::ptr::null_mut();
            if get_display_name(item.0, SIGDN_FILESYSPATH, &mut text) < 0 {
                if !text.is_null() {
                    CoTaskMemFree(text as *const c_void);
                }
                return None;
            }
            let path = from_wide(text);
            CoTaskMemFree(text as *const c_void);
            path
        }
    }

    /// Legacy folder picker, used only when the modern dialog cannot be created.
    fn legacy_pick_folder(title: &str) -> Option<PathBuf> {
        let title = wide(title);
        let mut display = [0u16; 260];
        // SAFETY: the buffers outlive the call and the returned PIDL is owned
        // by us until `CoTaskMemFree`.
        unsafe {
            let mut browse: BROWSEINFOW = zeroed();
            browse.hwndOwner = std::ptr::null_mut();
            browse.pszDisplayName = display.as_mut_ptr();
            browse.lpszTitle = title.as_ptr();
            browse.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX;
            let pidl = SHBrowseForFolderW(&browse);
            if pidl.is_null() {
                return None;
            }
            let mut buffer = vec![0u16; 32_768];
            let ok = SHGetPathFromIDListW(pidl, buffer.as_mut_ptr());
            CoTaskMemFree(pidl as *const c_void);
            if ok == 0 {
                return None;
            }
            from_wide(buffer.as_ptr())
        }
    }

    fn pick(folder: bool, title: String, initial: Option<PathBuf>) -> Option<PathBuf> {
        let work = move || {
            // SAFETY: this thread is the sole owner of its COM apartment and
            // balances CoInitializeEx with CoUninitialize.
            let initialized = unsafe {
                CoInitializeEx(
                    std::ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            };
            let result = match create_dialog() {
                Some(dialog) => {
                    configure(&dialog, folder, &title, initial.as_deref());
                    run_dialog(&dialog)
                }
                None if folder => legacy_pick_folder(&title),
                None => None,
            };
            if initialized >= 0 {
                unsafe { CoUninitialize() };
            }
            result
        };
        // The common dialog runs its own nested message loop; it must not run on
        // the UI thread or the window behind it stops repainting.
        match std::thread::Builder::new()
            .name("shell-dialog".into())
            .spawn(work)
        {
            Ok(handle) => handle.join().ok().flatten(),
            Err(error) => {
                tracing::warn!(%error, "failed to start the shell dialog thread");
                None
            }
        }
    }

    /// Ask the operator for a directory. `None` covers both Cancel and a dialog
    /// that could not be created; callers treat both as "unchanged".
    pub fn pick_folder(title: &str, initial: Option<&Path>) -> Option<PathBuf> {
        pick(true, title.to_owned(), initial.map(Path::to_path_buf))
    }

    /// Ask the operator for a file.
    pub fn pick_file(title: &str, initial: Option<&Path>) -> Option<PathBuf> {
        pick(false, title.to_owned(), initial.map(Path::to_path_buf))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn context_names_the_facts_that_decide_shell_access() {
            // The refusal message is only actionable when it says *why* the shell
            // said no, so the four facts must always be present.
            let text = context().to_string();
            for field in ["session=", "in_job=", "integrity=", "shell_window="] {
                assert!(text.contains(field), "{text}");
            }
        }

        #[test]
        fn wide_is_nul_terminated() {
            let encoded = wide("C:\\temp");
            assert_eq!(encoded.last(), Some(&0));
            assert_eq!(encoded.len(), "C:\\temp".len() + 1);
        }

        #[test]
        fn missing_folder_is_rejected_without_touching_the_shell() {
            let missing = Path::new("Z:\\definitely-not-here-9f31");
            let error = open_folder(missing).unwrap_err().to_string();
            assert!(error.contains("目录不存在"), "{error}");
        }

        #[test]
        fn from_wide_reads_until_the_terminator() {
            let text: Vec<u16> = "C:\\a".encode_utf16().chain(Some(0)).collect();
            assert_eq!(from_wide(text.as_ptr()).unwrap(), PathBuf::from("C:\\a"));
            assert!(from_wide(std::ptr::null()).is_none());
        }

        #[test]
        fn missing_paths_are_rejected_before_any_shell_call() {
            let missing_file = Path::new("Z:\\definitely-not-here-9f31\\steamcmd.exe");
            assert!(open_file(missing_file).is_err());
            assert!(reveal_path(missing_file).is_err());
        }
    }
}

#[cfg(windows)]
pub use imp::{
    context, copy_text, open_file, open_folder, pick_file, pick_folder, reveal_path, Context,
};

#[cfg(not(windows))]
mod imp {
    use std::fmt;
    use std::path::{Path, PathBuf};

    use anyhow::{bail, Result};

    /// Non-Windows placeholder so callers can log one shape everywhere.
    #[derive(Debug, Clone, Copy)]
    pub struct Context {
        pub session: u32,
        pub in_job: bool,
        pub integrity: &'static str,
        pub shell_window: bool,
    }

    impl fmt::Display for Context {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "session={} platform=non-windows", self.session)
        }
    }

    pub fn context() -> Context {
        Context {
            session: 0,
            in_job: false,
            integrity: "unknown",
            shell_window: false,
        }
    }

    pub fn copy_text(_text: &str) -> bool {
        false
    }

    pub fn open_folder(_path: &Path) -> Result<()> {
        bail!("opening a folder is only implemented on Windows")
    }

    pub fn open_file(_path: &Path) -> Result<()> {
        bail!("opening a file is only implemented on Windows")
    }

    pub fn reveal_path(_path: &Path) -> Result<()> {
        bail!("revealing a path is only implemented on Windows")
    }

    pub fn pick_folder(_title: &str, _initial: Option<&Path>) -> Option<PathBuf> {
        None
    }

    pub fn pick_file(_title: &str, _initial: Option<&Path>) -> Option<PathBuf> {
        None
    }
}

#[cfg(not(windows))]
pub use imp::{
    context, copy_text, open_file, open_folder, pick_file, pick_folder, reveal_path, Context,
};
