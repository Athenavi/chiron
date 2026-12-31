//! 桌面全局快捷键宿主：注册两个快捷键、在主线程轮询事件并分派。
//!
//! 线程模型：
//! - 每个快捷键由 `chiron-platform::hotkey::GlobalHotkey` 在专用 OS 线程上注册并泵送
//!   `WM_HOTKEY` 消息循环，事件经 mpsc 通道回到这里。
//! - GPUI 不允许从别的线程直接操作窗口，因此由 GPUI 前台任务每
//!   [`HOTKEY_POLL_INTERVAL`] 轮询一次通道；事件到达后在 UI 线程激活主窗口、切到 Chat
//!   页面或打开 Quick Ask 弹窗。
//! - 注册失败（被其他程序占用、平台不支持等）只记录警告，绝不阻止应用启动。
//!
//! 已知限制：主窗口 Chat 输入框的 `FocusHandle` 属于 `chiron-ui` 私有状态。本模块按
//! 现有公开 API 只能把主窗口激活并切到 Chat 页面，不能保证键盘光标落在 Chat 输入框。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;

use chiron_client::ChironClient;
use chiron_platform::hotkey::{GlobalHotkey, Hotkey, HotkeyRegistration};
use chiron_ui::AppShell;
use chiron_ui::i18n::Msg;
use gpui_kit::{AnyWindowHandle, App, Entity};
use tracing::{info, warn};

use crate::config::HotkeySettings;
use crate::quick_ask;

/// 注册 id：两个快捷键各有独立线程与消息队列，使用不同 id 便于诊断。
pub(crate) const FOCUS_CHAT_HOTKEY_ID: i32 = 0x484B;
/// Quick Ask 的注册 id。
pub(crate) const QUICK_ASK_HOTKEY_ID: i32 = 0x484C;
/// 前台任务的通道轮询间隔。仅为 UI 线程增加一次轻量 `try_recv`，不涉及网络或磁盘。
pub(crate) const HOTKEY_POLL_INTERVAL: Duration = Duration::from_millis(80);

/// 热键对应的用户意图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HotkeyIntent {
    /// 恢复主窗口并把 Chat 页面带到前台。
    FocusChat,
    /// 打开 Quick Ask 弹窗。
    QuickAsk,
}

impl HotkeyIntent {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::FocusChat => "focus_chat",
            Self::QuickAsk => "quick_ask",
        }
    }
}

/// 主窗口需要执行的显示动作；纯函数便于测试最小化/隐藏两种状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MainWindowActivation {
    /// 窗口可见但未最小化：显示并置前。
    Show,
    /// 窗口最小化：恢复后再置前。
    Restore,
}

/// 根据窗口是否最小化选择 `SW_SHOW` 或 `SW_RESTORE`。
pub(crate) const fn main_window_activation(is_iconic: bool) -> MainWindowActivation {
    if is_iconic {
        MainWindowActivation::Restore
    } else {
        MainWindowActivation::Show
    }
}

/// 两个全局快捷键注册的生命周期宿主；丢弃时两个热键线程都会注销并退出。
pub(crate) struct HotkeyHost {
    focus_chat: Option<HotkeyRegistration>,
    quick_ask: Option<HotkeyRegistration>,
}

impl HotkeyHost {
    /// 按配置注册全局快捷键。失败只告警；禁用/空白规格直接跳过。
    pub(crate) fn start(settings: &HotkeySettings) -> Self {
        let mut host = Self {
            focus_chat: None,
            quick_ask: None,
        };
        if !settings.enabled {
            info!("global hotkeys are disabled by configuration");
            return host;
        }
        match settings.parsed_focus_chat() {
            Ok(Some(hotkey)) => {
                host.focus_chat =
                    register_one(HotkeyIntent::FocusChat, FOCUS_CHAT_HOTKEY_ID, hotkey);
            }
            Ok(None) => info!(
                intent = "focus_chat",
                "global hotkey is disabled because its specification is empty"
            ),
            Err(error) => warn!(
                %error,
                intent = "focus_chat",
                "global hotkey specification is invalid; skipping this shortcut"
            ),
        }
        match settings.parsed_quick_ask() {
            Ok(Some(hotkey)) => {
                host.quick_ask = register_one(HotkeyIntent::QuickAsk, QUICK_ASK_HOTKEY_ID, hotkey);
            }
            Ok(None) => info!(
                intent = "quick_ask",
                "global hotkey is disabled because its specification is empty"
            ),
            Err(error) => warn!(
                %error,
                intent = "quick_ask",
                "global hotkey specification is invalid; skipping this shortcut"
            ),
        }
        host
    }

    /// 是否至少有一个快捷键注册成功。
    pub(crate) fn has_any(&self) -> bool {
        self.focus_chat.is_some() || self.quick_ask.is_some()
    }

    /// 非阻塞收集已触发的意图。同一意图的多次排队触发合并为一次。
    pub(crate) fn poll(&self) -> Vec<HotkeyIntent> {
        let mut intents = Vec::new();
        if let Some(registration) = &self.focus_chat {
            let mut fired = false;
            while registration.try_recv().is_ok() {
                fired = true;
            }
            if fired {
                intents.push(HotkeyIntent::FocusChat);
            }
        }
        if let Some(registration) = &self.quick_ask {
            let mut fired = false;
            while registration.try_recv().is_ok() {
                fired = true;
            }
            if fired {
                intents.push(HotkeyIntent::QuickAsk);
            }
        }
        intents
    }
}

fn register_one(intent: HotkeyIntent, id: i32, hotkey: Hotkey) -> Option<HotkeyRegistration> {
    match GlobalHotkey::register(id, hotkey) {
        Ok(registration) => {
            info!(
                hotkey = %hotkey,
                intent = intent.label(),
                "global hotkey registered"
            );
            Some(registration)
        }
        Err(error) => {
            // Conflict / Unsupported / OS failure: always non-fatal, and the remaining
            // shortcuts still register.
            warn!(
                %error,
                hotkey = %hotkey,
                intent = intent.label(),
                "global hotkey registration failed; continuing without this shortcut"
            );
            None
        }
    }
}

/// 在 GPUI 主线程上启动热键轮询任务。
///
/// 该函数必须在主窗口的构造回调中调用：`shell` 用于把主窗口切到 Chat，`main_window_handle`
/// 用于在 UI 线程激活/恢复主窗口（含最小化恢复），`host` 由任务持有直到应用退出。
pub(crate) fn spawn_event_poller(
    cx: &mut App,
    host: HotkeyHost,
    client: Arc<dyn ChironClient>,
    main_window: Arc<AtomicIsize>,
    main_window_handle: AnyWindowHandle,
    shell: Entity<AppShell>,
) {
    if !host.has_any() {
        return;
    }
    let quick_ask_open = Arc::new(AtomicBool::new(false));
    cx.spawn(async move |cx| {
        loop {
            let timer = cx.background_executor().timer(HOTKEY_POLL_INTERVAL);
            timer.await;
            let intents = host.poll();
            if intents.is_empty() {
                continue;
            }
            for intent in intents {
                match intent {
                    HotkeyIntent::FocusChat => {
                        let restored = activate_main_window(&main_window);
                        // GPUI's own activation restores a minimized window and raises it on
                        // the UI thread; the Win32 call above already did the immediate work.
                        let _ = main_window_handle
                            .update(cx, |_, window, _| window.activate_window());
                        shell.update(cx, |shell, cx| {
                            shell.select(Msg::NavChat);
                            cx.notify();
                        });
                        info!(
                            restored,
                            "focus-chat hotkey invoked: main window activated and Chat page selected"
                        );
                    }
                    HotkeyIntent::QuickAsk => {
                        if quick_ask_open.swap(true, Ordering::SeqCst) {
                            info!(
                                "quick-ask hotkey invoked while the popup is already open; keeping the existing popup"
                            );
                            continue;
                        }
                        info!("quick-ask hotkey invoked: opening Quick Ask");
                        cx.update(|cx| {
                            quick_ask::open_quick_ask_window(
                                cx,
                                Arc::clone(&client),
                                Some(main_window_handle),
                                Arc::clone(&quick_ask_open),
                            );
                        });
                    }
                }
            }
        }
    })
    .detach();
}

/// 通过已记录的 HWND 恢复/显示并置前主窗口。返回是否找到并操作了有效窗口。
pub(crate) fn activate_main_window(preferred: &Arc<AtomicIsize>) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, IsWindow, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };

        let raw = preferred.load(Ordering::SeqCst);
        if raw == 0 {
            warn!("hotkey: the main window handle has not been captured yet");
            return false;
        }
        let hwnd = raw as HWND;
        // SAFETY: HWNDs are opaque process-wide handles; IsWindow rejects stale values and
        // the stored handle is only ever written from the real GPUI window handle.
        if unsafe { IsWindow(hwnd) } == 0 {
            warn!(
                hwnd = raw,
                "hotkey: the stored main window handle is no longer valid"
            );
            return false;
        }
        // SAFETY: hwnd was just validated by IsWindow; these calls act only on that window.
        unsafe {
            let command = match main_window_activation(IsIconic(hwnd) != 0) {
                MainWindowActivation::Restore => SW_RESTORE,
                MainWindowActivation::Show => SW_SHOW,
            };
            ShowWindow(hwnd, command);
            SetForegroundWindow(hwnd);
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = preferred;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimized_main_window_restores_while_visible_window_is_shown() {
        assert_eq!(main_window_activation(true), MainWindowActivation::Restore);
        assert_eq!(main_window_activation(false), MainWindowActivation::Show);
        assert_ne!(main_window_activation(true), main_window_activation(false));
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn hotkey_ids_are_distinct_and_positive() {
        assert!(FOCUS_CHAT_HOTKEY_ID > 0);
        assert!(QUICK_ASK_HOTKEY_ID > 0);
        assert_ne!(FOCUS_CHAT_HOTKEY_ID, QUICK_ASK_HOTKEY_ID);
        assert_eq!(HotkeyIntent::FocusChat.label(), "focus_chat");
        assert_eq!(HotkeyIntent::QuickAsk.label(), "quick_ask");
    }

    #[test]
    fn disabled_configuration_registers_nothing() {
        let settings = HotkeySettings {
            enabled: false,
            focus_chat: "Ctrl+Shift+Space".into(),
            quick_ask: "Ctrl+Shift+Q".into(),
        };
        let host = HotkeyHost::start(&settings);
        assert!(!host.has_any());
        assert!(host.poll().is_empty());
    }

    #[test]
    fn blank_and_invalid_specs_are_skipped_without_touching_the_os() {
        let blank = HotkeySettings {
            enabled: true,
            focus_chat: "  ".into(),
            quick_ask: String::new(),
        };
        let host = HotkeyHost::start(&blank);
        assert!(!host.has_any());

        let invalid = HotkeySettings {
            enabled: true,
            focus_chat: "Ctrl+Banana".into(),
            quick_ask: "Ctrl+Banana".into(),
        };
        let host = HotkeyHost::start(&invalid);
        assert!(
            !host.has_any(),
            "invalid specs must not fall back to real hotkeys"
        );
        assert!(host.poll().is_empty());
    }
}
