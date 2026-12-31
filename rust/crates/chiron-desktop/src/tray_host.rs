//! 托盘图标的真实生命周期：独立 OS 线程创建隐藏顶层窗口并泵送消息。
//!
//! 选择独立线程而不是 GPUI 主线程，是因为 gpui 的窗口过程不会把 `WM_APP` 托盘回调转交给
//! 调用方；独立线程上的隐藏窗口可以用自己的窗口过程处理托盘回调、`TaskbarCreated` 广播与
//! `WM_CLOSE`。线程内部持有 `TrayService`（`!Send`），所有 Win32 调用与析构都在该线程上
//! 完成；主线程与通知轮询线程只能通过 `PostMessageW` 发命令。
//!
//! 该窗口是**不可见的顶层窗口**而不是 `HWND_MESSAGE` 窗口：message-only 窗口收不到
//! `TaskbarCreated` 广播，Explorer 重启后不会自动重建托盘图标。

use std::sync::Arc;
use std::sync::atomic::AtomicIsize;
use std::thread::JoinHandle;

/// 托盘线程的控制信号（可克隆、可在线程间传递）。
#[derive(Debug, Clone, Copy)]
pub struct TraySignal {
    #[cfg(windows)]
    hwnd: isize,
}

impl TraySignal {
    /// 请求托盘线程把未读数更新为 `unread`。这只是投递一条窗口消息，不阻塞调用线程；
    /// 托盘线程退出后调用会安全地失败并记录。
    pub fn set_unread(&self, unread: u32) {
        #[cfg(windows)]
        {
            // SAFETY: `hwnd` 是本进程托盘线程创建的窗口句柄；窗口销毁后 PostMessageW 只会
            // 返回失败，不会解引用该值。
            let posted = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    self.hwnd as windows_sys::Win32::Foundation::HWND,
                    windows_tray::TRAY_COMMAND_MESSAGE,
                    0,
                    unread as windows_sys::Win32::Foundation::LPARAM,
                )
            };
            if posted == 0 {
                tracing::warn!(
                    unread,
                    "failed to post the tray unread update; the tray thread may have exited"
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = unread;
        }
    }
}

/// 托盘线程句柄。`Drop`/`shutdown` 会请求线程退出并等待它注销图标。
pub struct TrayHandle {
    signal: TraySignal,
    #[cfg(windows)]
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// 启动托盘线程并等待窗口与图标注册完成（最多 5 秒）。
    ///
    /// `main_window` 由 GPUI 窗口创建回调写入真实 HWND；写入前/失效时托盘线程会退回到
    /// `EnumWindows` 查找本进程可见的顶层窗口。
    #[cfg(windows)]
    pub fn spawn(main_window: Arc<AtomicIsize>) -> Result<Self, String> {
        windows_tray::spawn(main_window)
    }

    /// 非 Windows 平台没有托盘。
    #[cfg(not(windows))]
    pub fn spawn(_main_window: Arc<AtomicIsize>) -> Result<Self, String> {
        Err("the desktop tray is only supported on Windows".to_owned())
    }

    /// 未读数信号，可交给通知轮询线程。
    pub fn signal(&self) -> TraySignal {
        self.signal
    }

    /// 托盘隐藏窗口的 HWND 原始值（诊断/日志用）。
    pub fn hwnd(&self) -> isize {
        #[cfg(windows)]
        {
            self.signal.hwnd
        }
        #[cfg(not(windows))]
        {
            let _ = &self.signal;
            0
        }
    }

    /// 请求托盘线程退出并等待其注销图标；可重复调用。
    pub fn shutdown(&mut self) {
        #[cfg(windows)]
        {
            let Some(thread) = self.thread.take() else {
                return;
            };
            // SAFETY: `hwnd` 是托盘线程创建的隐藏窗口；即使线程已结束，PostMessageW 也只会
            // 失败而不会访问无效内存。
            let posted = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    self.signal.hwnd as windows_sys::Win32::Foundation::HWND,
                    windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                    0,
                    0,
                )
            };
            if posted == 0 {
                tracing::warn!("failed to post WM_CLOSE to the tray window during shutdown");
            }
            if thread.join().is_err() {
                tracing::warn!("the tray thread panicked");
            } else {
                tracing::info!("tray thread stopped and its icon was removed");
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
mod windows_tray {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use chiron_platform::tray::{
        DEFAULT_CALLBACK_MESSAGE, StockIcon, TrayConfig, TrayEvent, TrayHost, TrayIconSource,
        TrayMenu, TrayService,
    };
    use tracing::{info, warn};
    use windows_sys::Win32::Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GetMessageW,
        GetWindow, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MSG,
        PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SW_RESTORE,
        SW_SHOW, SetForegroundWindow, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY,
        WNDCLASSEXW,
    };
    use windows_sys::core::BOOL;

    use super::{TrayHandle, TraySignal};

    pub(super) const TRAY_COMMAND_MESSAGE: u32 = WM_APP + 0x60;
    const TRAY_WINDOW_CLASS: &str = "ChironTrayHiddenWindow";
    const TRAY_WINDOW_TITLE: &str = "Chiron Tray";
    const TASKBAR_CREATED_MESSAGE_NAME: &str = "TaskbarCreated";
    const TRAY_OPEN_ID: u32 = 1;
    const TRAY_QUIT_ID: u32 = 2;
    const READY_TIMEOUT: Duration = Duration::from_secs(5);
    const GW_OWNER: u32 = 4;

    #[derive(Debug)]
    enum TrayCommand {
        SetUnread(u32),
        TaskbarCreated,
        Open,
        Menu,
    }

    struct TrayQueue {
        taskbar_created: u32,
        commands: VecDeque<TrayCommand>,
    }

    thread_local! {
        /// 窗口过程只把事件放入这个线程本地队列；真正的 `TrayService` 调用在主循环里完成，
        /// 这样 `TrackPopupMenuEx` 的模态循环里收到的命令不会重入 `&mut TrayService`。
        static TRAY_QUEUE: RefCell<TrayQueue> = RefCell::new(TrayQueue {
            taskbar_created: 0,
            commands: VecDeque::new(),
        });
    }

    pub(super) fn spawn(main_window: Arc<AtomicIsize>) -> Result<TrayHandle, String> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let thread = thread::Builder::new()
            .name("chiron-tray".to_owned())
            .spawn(move || tray_thread(main_window, ready_tx))
            .map_err(|error| format!("failed to spawn the tray thread: {error}"))?;
        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(hwnd)) => Ok(TrayHandle {
                signal: TraySignal { hwnd },
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                drop(thread);
                Err("the tray thread did not report readiness within 5 seconds".to_owned())
            }
        }
    }

    fn tray_thread(main_window: Arc<AtomicIsize>, ready: mpsc::SyncSender<Result<isize, String>>) {
        // SAFETY: null requests the module handle of the current executable.
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name = wide(TRAY_WINDOW_CLASS);
        // SAFETY: WNDCLASSEXW is a plain C struct; zeroing is valid before fields are set.
        let mut class: WNDCLASSEXW = unsafe { zeroed() };
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(tray_window_proc);
        class.hInstance = hinstance;
        class.lpszClassName = class_name.as_ptr();
        // SAFETY: `class` is fully initialized above and lives for the duration of the call.
        let atom = unsafe { RegisterClassExW(&class) };
        if atom == 0 {
            // SAFETY: GetLastError has no preconditions and is read immediately after failure.
            let error = unsafe { GetLastError() };
            if error != ERROR_CLASS_ALREADY_EXISTS {
                let _ = ready.send(Err(format!(
                    "RegisterClassExW failed with Windows error {error}"
                )));
                return;
            }
        }
        let title = wide(TRAY_WINDOW_TITLE);
        // SAFETY: class name/title are NUL-terminated and alive for the call; no parent, menu or
        // extra parameters are needed. The window has no WS_VISIBLE style and zero size.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            // SAFETY: read immediately after the failed call.
            let error = unsafe { GetLastError() };
            let _ = ready.send(Err(format!(
                "CreateWindowExW failed with Windows error {error}"
            )));
            return;
        }

        let config =
            TrayConfig::new(TrayIconSource::Stock(StockIcon::Application)).with_tooltip("Chiron");
        let mut service = match TrayService::new(TrayHost::from_raw(hwnd as isize), config) {
            Ok(service) => service,
            Err(error) => {
                // SAFETY: the window was created by this thread and has never been shown.
                unsafe {
                    DestroyWindow(hwnd);
                }
                let _ = ready.send(Err(format!("tray icon registration failed: {error}")));
                return;
            }
        };
        let taskbar_name = wide(TASKBAR_CREATED_MESSAGE_NAME);
        // SAFETY: `taskbar_name` is NUL-terminated and alive for the call. A zero return means the
        // message could not be registered; TaskbarCreated re-registration is then disabled.
        let taskbar_created = unsafe { RegisterWindowMessageW(taskbar_name.as_ptr()) };
        TRAY_QUEUE.with(|queue| {
            let mut queue = queue.borrow_mut();
            queue.taskbar_created = taskbar_created;
            queue.commands.clear();
        });
        if ready.send(Ok(hwnd as isize)).is_err() {
            // The caller gave up waiting; clean up everything on this thread now.
            drop(service);
            // SAFETY: the window was created by this thread and never handed to a live owner.
            unsafe {
                DestroyWindow(hwnd);
            }
            return;
        }
        info!(
            hwnd = hwnd as isize,
            taskbar_created_message = taskbar_created,
            "desktop tray window created and icon registered"
        );

        let mut desired_unread = 0u32;
        // SAFETY: MSG is a plain C struct; zeroing is a valid initial state for GetMessageW.
        let mut message: MSG = unsafe { zeroed() };
        loop {
            // SAFETY: `message` is a valid out-pointer, hwnd filter is null (all messages of this
            // thread) and the filter range 0..0 means no filtering.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                if result == -1 {
                    // SAFETY: read immediately after the failed call.
                    let error = unsafe { GetLastError() };
                    warn!(error, "the tray message loop failed");
                }
                break;
            }
            // SAFETY: `message` was filled by GetMessageW; both calls take a pointer to it.
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            // Drain outside the window procedure and outside any RefCell borrow.
            let commands: Vec<TrayCommand> =
                TRAY_QUEUE.with(|queue| queue.borrow_mut().commands.drain(..).collect());
            for command in commands {
                match command {
                    TrayCommand::SetUnread(unread) => {
                        desired_unread = unread;
                        if let Err(error) = service.set_unread(unread) {
                            warn!(
                                %error,
                                unread,
                                "failed to update the tray unread badge; it is retried after the next TaskbarCreated"
                            );
                        }
                    }
                    TrayCommand::TaskbarCreated => match service.re_register() {
                        Ok(()) => {
                            if service.unread() != desired_unread
                                && let Err(error) = service.set_unread(desired_unread)
                            {
                                warn!(%error, "failed to restore the tray unread badge after TaskbarCreated");
                            }
                            info!(
                                "tray icon re-registered after Explorer's TaskbarCreated broadcast"
                            );
                        }
                        Err(error) => {
                            warn!(%error, "failed to re-register the tray icon after TaskbarCreated")
                        }
                    },
                    TrayCommand::Open => open_main_window(&main_window),
                    TrayCommand::Menu => {
                        let menu = TrayMenu::new()
                            .item(TRAY_OPEN_ID, "打开 Chiron")
                            .separator()
                            .item(TRAY_QUIT_ID, "退出");
                        match service.show_menu(&menu) {
                            Ok(Some(TRAY_OPEN_ID)) => open_main_window(&main_window),
                            Ok(Some(TRAY_QUIT_ID)) => close_main_window(&main_window),
                            Ok(Some(other)) => warn!(command = other, "unknown tray menu command"),
                            Ok(None) => {}
                            Err(error) => warn!(%error, "failed to show the tray context menu"),
                        }
                    }
                }
            }
        }
        // Drop the service on its creating thread: NIM_DELETE and owned HICON cleanup happen here.
        drop(service);
        info!("tray icon unregistered and tray thread exiting");
    }

    unsafe extern "system" fn tray_window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            // WM_CLOSE is posted by TrayHandle::shutdown; destroy the hidden window and let
            // WM_DESTROY end the message loop.
            WM_CLOSE => {
                // SAFETY: `hwnd` is this window, delivered by the window manager.
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            WM_DESTROY => {
                // SAFETY: PostQuitMessage has no preconditions.
                unsafe {
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ => {}
        }
        let handled = TRAY_QUEUE.with(|queue| {
            let mut queue = queue.borrow_mut();
            if message == DEFAULT_CALLBACK_MESSAGE {
                match TrayEvent::from_callback(lparam) {
                    TrayEvent::ContextMenu => queue.commands.push_back(TrayCommand::Menu),
                    TrayEvent::Click | TrayEvent::DoubleClick => {
                        queue.commands.push_back(TrayCommand::Open)
                    }
                    _ => {}
                }
                return true;
            }
            if message == TRAY_COMMAND_MESSAGE {
                queue
                    .commands
                    .push_back(TrayCommand::SetUnread(lparam as u32));
                return true;
            }
            if queue.taskbar_created != 0 && message == queue.taskbar_created {
                queue.commands.push_back(TrayCommand::TaskbarCreated);
                return true;
            }
            false
        });
        if handled {
            return 0;
        }
        // SAFETY: `hwnd`/`message`/`wparam`/`lparam` come from the window manager, and wparam is
        // only passed through here (not inspected).
        let _ = wparam;
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    struct EnumState {
        pid: u32,
        found: HWND,
    }

    unsafe extern "system" fn enum_main_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the pointer to `EnumState` owned by main_window_handle for the
        // duration of EnumWindows; the callback runs synchronously on this thread.
        let state = unsafe { &mut *(lparam as *mut EnumState) };
        let mut pid = 0u32;
        // SAFETY: `hwnd` is provided by EnumWindows and `pid` is a valid out-pointer.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        // SAFETY: all three calls only inspect the window handle. Visible, unowned top-level
        // windows are the GPUI main window candidates; the tray window is hidden.
        let candidate = pid == state.pid
            && unsafe { IsWindowVisible(hwnd) } != 0
            && unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
        if candidate {
            state.found = hwnd;
            return 0;
        }
        1
    }

    fn main_window_handle(preferred: &Arc<AtomicIsize>) -> Option<HWND> {
        let stored = preferred.load(Ordering::SeqCst);
        if stored != 0 {
            let hwnd = stored as HWND;
            // SAFETY: IsWindow only inspects the handle value; a stale handle returns 0.
            if unsafe { IsWindow(hwnd) } != 0 {
                return Some(hwnd);
            }
        }
        let mut state = EnumState {
            pid: std::process::id(),
            found: null_mut(),
        };
        // SAFETY: `state` lives for the synchronous enumeration; the callback may write to it.
        unsafe {
            EnumWindows(
                Some(enum_main_windows),
                (&mut state as *mut EnumState) as LPARAM,
            );
        }
        (!state.found.is_null()).then_some(state.found)
    }

    fn open_main_window(main_window: &Arc<AtomicIsize>) {
        let Some(hwnd) = main_window_handle(main_window) else {
            warn!("tray: no Chiron main window is available to restore");
            return;
        };
        // SAFETY: `hwnd` was validated by IsWindow or returned by EnumWindows.
        unsafe {
            let command = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, command);
            SetForegroundWindow(hwnd);
        }
        info!(
            hwnd = hwnd as isize,
            "tray: restored and raised the Chiron main window"
        );
    }

    fn close_main_window(main_window: &Arc<AtomicIsize>) {
        let Some(hwnd) = main_window_handle(main_window) else {
            warn!(
                "tray: quit was requested but no Chiron main window was found; the window must close to exit gracefully"
            );
            return;
        };
        // SAFETY: `hwnd` was validated by IsWindow or returned by EnumWindows. Posting WM_CLOSE
        // drives GPUI's normal close path (LastWindowClosed -> app quit -> run returns).
        let posted = unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        if posted == 0 {
            // SAFETY: read immediately after the failed call.
            let error = unsafe { GetLastError() };
            warn!(
                error,
                "tray: failed to post WM_CLOSE to the Chiron main window"
            );
        } else {
            info!(
                hwnd = hwnd as isize,
                "tray: WM_CLOSE posted to the Chiron main window for graceful exit"
            );
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
