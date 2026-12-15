//! Minimal native Windows tray icon with a two-item menu.
//!
//! The tray owns a hidden message-only window on a dedicated thread. It never
//! touches the Slint window and never starts another process.

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use anyhow::{anyhow, Context, Result};
    use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, LoadCursorW, LoadImageW,
        PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
        SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, UnregisterClassW, GWLP_USERDATA,
        IDC_ARROW, IMAGE_ICON, LR_SHARED, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP,
        WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    const TRAY_ID: u32 = 1;
    const TRAY_CALLBACK: u32 = WM_APP + 41;
    const TRAY_REFRESH: u32 = WM_APP + 42;
    const MENU_SHOW: usize = 1;
    const MENU_QUIT: usize = 2;

    unsafe extern "system" {
        fn GetWindowLongPtrW(hwnd: HWND, index: i32) -> isize;
    }

    #[derive(Debug, Clone)]
    pub struct TrayLabels {
        pub show_window: String,
        pub quit: String,
        pub tooltip: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrayEvent {
        Show,
        Quit,
    }

    #[derive(Clone)]
    pub struct TrayHandle {
        hwnd: isize,
        labels: Arc<Mutex<TrayLabels>>,
    }

    impl TrayHandle {
        pub fn update_labels(&self, labels: TrayLabels) {
            if let Ok(mut current) = self.labels.lock() {
                *current = labels;
            }
            // SAFETY: the handle only exists while TrayRuntime keeps the tray
            // thread's hidden window alive.
            unsafe {
                PostMessageW(self.hwnd as HWND, TRAY_REFRESH, 0, 0);
            }
        }
    }

    pub struct TrayRuntime {
        handle: TrayHandle,
        worker: Option<JoinHandle<()>>,
    }

    impl TrayRuntime {
        pub fn spawn(labels: TrayLabels) -> Result<(Self, Receiver<TrayEvent>)> {
            let labels = Arc::new(Mutex::new(labels));
            let (event_tx, event_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let labels_for_thread = labels.clone();
            let worker = std::thread::Builder::new()
                .name("native-tray".into())
                .spawn(move || run_tray_thread(event_tx, labels_for_thread, ready_tx))
                .context("failed to start tray thread")?;
            let hwnd = match ready_rx.recv() {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = worker.join();
                    return Err(error).context("tray thread stopped before becoming ready");
                }
            };
            if hwnd == 0 {
                let _ = worker.join();
                return Err(anyhow!("failed to create the native tray icon"));
            }
            Ok((
                Self {
                    handle: TrayHandle { hwnd, labels },
                    worker: Some(worker),
                },
                event_rx,
            ))
        }

        pub fn handle(&self) -> TrayHandle {
            self.handle.clone()
        }
    }

    impl Drop for TrayRuntime {
        fn drop(&mut self) {
            // SAFETY: TrayRuntime owns the live hidden window for its handle.
            unsafe {
                PostMessageW(self.handle.hwnd as HWND, WM_CLOSE, 0, 0);
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    struct TrayContext {
        events: Sender<TrayEvent>,
        labels: Arc<Mutex<TrayLabels>>,
        icon_data: NOTIFYICONDATAW,
        taskbar_created: u32,
    }

    fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain(Some(0)).collect()
    }

    fn copy_wide(destination: &mut [u16], text: &str) {
        destination.fill(0);
        let limit = destination.len().saturating_sub(1);
        for (slot, unit) in destination.iter_mut().take(limit).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    // `1usize as *const u16` is Win32 MAKEINTRESOURCE(1), not a dereferenceable
    // pointer; replacing it with ptr::dangling would lose the resource ID.
    #[allow(clippy::manual_dangling_ptr)]
    fn run_tray_thread(
        event_tx: Sender<TrayEvent>,
        labels: Arc<Mutex<TrayLabels>>,
        ready_tx: mpsc::SyncSender<isize>,
    ) {
        // SAFETY: the hidden window, icon and context all live for the whole
        // message loop and are destroyed before the thread exits.
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let class_name = wide(format!("SteamserverDownloaderTray-{}", std::process::id()));
            let window_name = wide("Steamserver Downloader");
            let icon = LoadImageW(
                module,
                1usize as *const u16,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CXSMICON),
                LR_SHARED,
            );
            if icon.is_null() {
                tracing::warn!(
                    error = GetLastError(),
                    "native tray icon resource could not be loaded"
                );
            }
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: module,
                hIcon: icon,
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                lpszClassName: class_name.as_ptr(),
                ..WNDCLASSW::default()
            };
            if RegisterClassW(&class) == 0 {
                tracing::warn!(
                    error = GetLastError(),
                    "native tray window class registration failed"
                );
                let _ = ready_tx.send(0);
                return;
            }

            let context = Box::new(TrayContext {
                events: event_tx,
                labels: labels.clone(),
                icon_data: NOTIFYICONDATAW::default(),
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            });
            let context_ptr = Box::into_raw(context);
            // A message-only window is removed from the normal window tree and
            // therefore never receives the TaskbarCreated broadcast after
            // Explorer restarts. Keep a top-level window hidden with no style
            // and no parent so the tray icon can re-register correctly.
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                module,
                context_ptr.cast(),
            );
            if hwnd.is_null() {
                tracing::warn!(
                    error = GetLastError(),
                    "native tray hidden window creation failed"
                );
                drop(Box::from_raw(context_ptr));
                UnregisterClassW(class_name.as_ptr(), module);
                let _ = ready_tx.send(0);
                return;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, context_ptr as isize);
            let context = &mut *context_ptr;
            context.icon_data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            context.icon_data.hWnd = hwnd;
            context.icon_data.uID = TRAY_ID;
            context.icon_data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            context.icon_data.uCallbackMessage = TRAY_CALLBACK;
            context.icon_data.hIcon = icon;
            if let Ok(labels) = context.labels.lock() {
                copy_wide(&mut context.icon_data.szTip, &labels.tooltip);
            }
            if Shell_NotifyIconW(NIM_ADD, &context.icon_data) == 0 {
                tracing::warn!(
                    error = GetLastError(),
                    icon_is_null = icon.is_null(),
                    "Shell_NotifyIconW(NIM_ADD) failed"
                );
                DestroyWindow(hwnd);
                drop(Box::from_raw(context_ptr));
                UnregisterClassW(class_name.as_ptr(), module);
                let _ = ready_tx.send(0);
                return;
            }
            let _ = ready_tx.send(hwnd as isize);

            let mut message = MSG::default();
            loop {
                let result = GetMessageW(&mut message, std::ptr::null_mut(), 0, 0);
                if result <= 0 {
                    break;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }

            Shell_NotifyIconW(NIM_DELETE, &context.icon_data);
            let _ = DestroyWindow(hwnd);
            drop(Box::from_raw(context_ptr));
            UnregisterClassW(class_name.as_ptr(), module);
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let context = &mut *pointer;
        if message == context.taskbar_created {
            Shell_NotifyIconW(NIM_ADD, &context.icon_data);
            return 0;
        }
        match message {
            TRAY_CALLBACK => {
                let notification = lparam as u32;
                if notification == WM_LBUTTONUP {
                    let _ = context.events.send(TrayEvent::Show);
                } else if notification == WM_RBUTTONUP || notification == WM_CONTEXTMENU {
                    show_menu(hwnd, context);
                }
                0
            }
            TRAY_REFRESH => {
                let mut data = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: TRAY_ID,
                    uFlags: NIF_TIP,
                    ..NOTIFYICONDATAW::default()
                };
                if let Ok(labels) = context.labels.lock() {
                    copy_wide(&mut data.szTip, &labels.tooltip);
                }
                Shell_NotifyIconW(NIM_MODIFY, &data);
                0
            }
            WM_COMMAND => {
                match wparam & 0xffff {
                    MENU_SHOW => {
                        let _ = context.events.send(TrayEvent::Show);
                    }
                    MENU_QUIT => {
                        let _ = context.events.send(TrayEvent::Quit);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }

    unsafe fn show_menu(hwnd: HWND, context: &TrayContext) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let labels = context
            .labels
            .lock()
            .map(|labels| labels.clone())
            .unwrap_or(TrayLabels {
                show_window: "Show window".into(),
                quit: "Exit".into(),
                tooltip: "Steamserver Downloader".into(),
            });
        let show = wide(&labels.show_window);
        let quit = wide(&labels.quit);
        AppendMenuW(menu, MF_STRING, MENU_SHOW, show.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());

        let mut point = POINT::default();
        GetCursorPos(&mut point);
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);
        match command as usize {
            MENU_SHOW => {
                let _ = context.events.send(TrayEvent::Show);
            }
            MENU_QUIT => {
                let _ = context.events.send(TrayEvent::Quit);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn wide_copy_is_terminated_and_truncated() {
            let mut buffer = [1u16; 5];
            copy_wide(&mut buffer, "abcdef");
            assert_eq!(&buffer[..4], &[97u16, 98, 99, 100]);
            assert_eq!(buffer[4], 0);
        }
    }
}

#[cfg(windows)]
pub use imp::{TrayEvent, TrayHandle, TrayLabels, TrayRuntime};

#[cfg(not(windows))]
mod imp {
    use std::sync::mpsc::{self, Receiver};

    use anyhow::{anyhow, Result};

    #[derive(Debug, Clone)]
    pub struct TrayLabels {
        pub show_window: String,
        pub quit: String,
        pub tooltip: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrayEvent {
        Show,
        Quit,
    }

    #[derive(Clone)]
    pub struct TrayHandle;

    impl TrayHandle {
        pub fn update_labels(&self, _labels: TrayLabels) {}
    }

    pub struct TrayRuntime;

    impl TrayRuntime {
        pub fn spawn(_labels: TrayLabels) -> Result<(Self, Receiver<TrayEvent>)> {
            Err(anyhow!("native tray is only available on Windows"))
        }

        pub fn handle(&self) -> TrayHandle {
            TrayHandle
        }
    }

    pub fn _unused_receiver() -> Receiver<TrayEvent> {
        mpsc::channel().1
    }
}

#[cfg(not(windows))]
pub use imp::{TrayEvent, TrayHandle, TrayLabels, TrayRuntime};
