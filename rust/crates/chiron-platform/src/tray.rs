//! Windows 托盘图标、未读角标、tooltip 与原生弹出菜单。
//!
//! 设计约束：
//!
//! - [`TrayService`] 不创建窗口、不启动消息循环，也不会在模块内部主动显示任何 UI；它只通过
//!   `Shell_NotifyIconW` 管理一个托盘图标。
//! - 调用方必须提供一个仍然存活、位于创建线程上的窗口句柄（[`TrayHost`]），并在该线程上
//!   持续泵送消息。托盘回调通过 `uCallbackMessage` 投递到该窗口；窗口过程需把该消息的
//!   `lParam` 交给 [`TrayEvent::from_callback`] 解码。
//! - 本模块按“一个窗口一个回调消息”工作，不解析 `lParam` 高位的图标 ID；同一窗口上的
//!   多个托盘图标必须使用不同的回调消息。
//! - 若 UI 框架的窗口过程不转发未知的 `WM_APP` 消息（gpui 的 Windows 后端把未处理消息交给
//!   `DefWindowProcW`），调用方应在同一 UI 线程上创建一个隐藏的 message-only 窗口作为
//!   [`TrayHost`]，由它的窗口过程转发回调消息；本模块不创建窗口。
//! - `TrayService` 是 `!Send`/`!Sync` 的：所有方法必须在创建它的 UI 线程上调用，否则返回
//!   [`PlatformError::TrayThreadMismatch`]。`Drop` 时尽力注销图标并释放自己拥有的 HICON。
//! - 非 Windows 平台上构造与所有操作都返回 [`PlatformError::Unsupported`]。
//!
//! 图标通过 `LoadImageW` 按系统小图标尺寸加载：`Stock`/`Resource` 使用 `LR_SHARED`
//! （系统持有，不销毁）；`File` 加载的 HICON 由服务拥有并在替换/析构时销毁。未读数大于 0
//! 时，服务会在内存中把数字合成到图标右上角（1–9 显示数字，≥10 显示 `9+`），并同步写入
//! tooltip 的 ` (N)` 后缀；未读数为 0 时恢复基础图标。
//!
//! Explorer 重启后托盘图标会消失。调用方应监听 `RegisterWindowMessageW("TaskbarCreated")`
//! 并在收到后、于同一 UI 线程调用 [`TrayService::re_register`]。

use std::collections::HashSet;
use std::marker::PhantomData;
use std::path::PathBuf;

use crate::PlatformError;

#[cfg(windows)]
use std::mem::{size_of, zeroed};
#[cfg(windows)]
use std::ptr::{null, null_mut};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT};
#[cfg(windows)]
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP,
    HGDIOBJ,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
#[cfg(windows)]
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetIconInfo, GetSystemMetrics, GetWindowThreadProcessId, HICON, ICONINFO, IDI_APPLICATION,
    IDI_ERROR, IDI_INFORMATION, IDI_SHIELD, IDI_WARNING, IMAGE_ICON, LR_LOADFROMFILE, LR_SHARED,
    LoadImageW, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, SM_CXSMICON,
    SM_CYSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, WM_NULL,
};

/// `NOTIFYICONDATAW::szTip` 的 UTF-16 容量（含结尾 NUL）。
const TIP_CAPACITY: usize = 128;
/// 托盘 tooltip 允许的最大 UTF-16 码元数。
pub const MAX_TOOLTIP_UTF16: usize = TIP_CAPACITY - 1;
/// 默认托盘图标 ID。
pub const DEFAULT_ICON_ID: u32 = 1;
/// 默认回调消息（`WM_APP + 0x51`）。
pub const DEFAULT_CALLBACK_MESSAGE: u32 = 0x8000 + 0x51;

const WM_APP: u32 = 0x8000;
const WM_APP_END: u32 = 0xBFFF;
const MAX_ICON_ID: u32 = 0xFFFF;
const MAX_MENU_ENTRIES: usize = 128;
const MAX_MENU_LABEL_UTF16: usize = 256;
/// 菜单命令 ID 上限；`0xF000` 及以上保留给系统菜单。
const MAX_MENU_ID: u32 = 0xEFFF;

const WM_LBUTTONUP_CODE: u32 = 0x0202;
const WM_LBUTTONDBLCLK_CODE: u32 = 0x0203;
const WM_RBUTTONUP_CODE: u32 = 0x0205;
const WM_CONTEXTMENU_CODE: u32 = 0x007B;
const NIN_SELECT_CODE: u32 = 1024;
const NIN_KEYSELECT_CODE: u32 = 1025;
const NIN_BALLOONTIMEOUT_CODE: u32 = 1028;
const NIN_BALLOONUSERCLICK_CODE: u32 = 1029;
const NIN_POPUPOPEN_CODE: u32 = 1030;
const NIN_POPUPCLOSE_CODE: u32 = 1031;

/// 托盘回调消息所属的宿主窗口句柄。
///
/// 它只是一个不透明句柄值，不拥有窗口。调用方必须保证窗口在 [`TrayService`] 存活期间有效，
/// 且创建该服务的线程正在泵送该窗口的消息。Windows 上可从 `raw-window-handle` 的
/// `RawWindowHandle::Win32.hwnd` 转换而来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrayHost(isize);

impl TrayHost {
    /// 从裸窗口句柄构造；`0`/空句柄会在 [`TrayService::new`] 中被拒绝。
    pub const fn from_raw(hwnd: isize) -> Self {
        Self(hwnd)
    }

    /// 返回裸窗口句柄。
    pub const fn as_raw(self) -> isize {
        self.0
    }

    /// 是否为空句柄。
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// 系统内置图标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockIcon {
    /// `IDI_APPLICATION`。
    Application,
    /// `IDI_INFORMATION`。
    Information,
    /// `IDI_WARNING`。
    Warning,
    /// `IDI_ERROR`。
    Error,
    /// `IDI_SHIELD`。
    Shield,
}

impl StockIcon {
    #[cfg(windows)]
    const fn resource_id(self) -> windows_sys::core::PCWSTR {
        match self {
            Self::Application => IDI_APPLICATION,
            Self::Information => IDI_INFORMATION,
            Self::Warning => IDI_WARNING,
            Self::Error => IDI_ERROR,
            Self::Shield => IDI_SHIELD,
        }
    }
}

/// 托盘图标来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayIconSource {
    /// 系统内置图标。
    Stock(StockIcon),
    /// 当前可执行模块中的图标资源 ID（必须非 0）。
    Resource(u16),
    /// `.ico`/可执行文件路径；加载出的 HICON 由 [`TrayService`] 拥有。
    File(PathBuf),
}

/// 托盘图标创建配置。
///
/// 通过 builder 方法设置 tooltip、未读数、图标 ID 与回调消息；构造后由
/// [`TrayConfig::validate`] 做纯参数校验。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayConfig {
    icon: TrayIconSource,
    tooltip: String,
    unread: u32,
    icon_id: u32,
    callback_message: u32,
}

impl TrayConfig {
    /// 以给定图标源创建配置；默认 tooltip 为 `Chiron`，未读数为 0，使用
    /// [`DEFAULT_ICON_ID`] 与 [`DEFAULT_CALLBACK_MESSAGE`]。
    pub fn new(icon: TrayIconSource) -> Self {
        Self {
            icon,
            tooltip: "Chiron".to_string(),
            unread: 0,
            icon_id: DEFAULT_ICON_ID,
            callback_message: DEFAULT_CALLBACK_MESSAGE,
        }
    }

    /// 设置基础 tooltip（不含未读数后缀）。
    pub fn with_tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = tooltip.into();
        self
    }

    /// 设置初始未读数；它决定初始角标图标与 tooltip 后缀。
    pub fn with_unread(mut self, unread: u32) -> Self {
        self.unread = unread;
        self
    }

    /// 设置 `NOTIFYICONDATAW::uID`。
    pub fn with_icon_id(mut self, icon_id: u32) -> Self {
        self.icon_id = icon_id;
        self
    }

    /// 设置托盘回调消息；必须在 `WM_APP..=WM_APP + 0x3FFF` 范围内。
    pub fn with_callback_message(mut self, callback_message: u32) -> Self {
        self.callback_message = callback_message;
        self
    }

    /// 基础 tooltip。
    pub fn tooltip(&self) -> &str {
        &self.tooltip
    }

    /// 初始未读数。
    pub fn unread(&self) -> u32 {
        self.unread
    }

    /// 图标 ID。
    pub fn icon_id(&self) -> u32 {
        self.icon_id
    }

    /// 回调消息。
    pub fn callback_message(&self) -> u32 {
        self.callback_message
    }

    /// 图标来源。
    pub fn icon(&self) -> &TrayIconSource {
        &self.icon
    }

    /// 只做纯参数校验，不接触窗口或 Win32 API。
    ///
    /// # 错误
    ///
    /// tooltip 为空/含控制字符/超过 127 个 UTF-16 码元、图标 ID 越界、回调消息不在
    /// `WM_APP` 范围、资源 ID 为 0 或图标路径为空时返回
    /// [`PlatformError::InvalidTrayConfig`]。
    pub fn validate(&self) -> Result<(), PlatformError> {
        validate_tooltip(&self.tooltip)?;
        if self.icon_id == 0 || self.icon_id > MAX_ICON_ID {
            return Err(invalid_tray_config(format!(
                "icon id must be in 1..={MAX_ICON_ID}"
            )));
        }
        if !(WM_APP..=WM_APP_END).contains(&self.callback_message) {
            return Err(invalid_tray_config(format!(
                "callback message must be in WM_APP..=WM_APP+0x3FFF, got 0x{:X}",
                self.callback_message
            )));
        }
        match &self.icon {
            TrayIconSource::Stock(_) => {}
            TrayIconSource::Resource(0) => {
                return Err(invalid_tray_config("icon resource id must not be 0"));
            }
            TrayIconSource::Resource(_) => {}
            TrayIconSource::File(path) => {
                if path.as_os_str().is_empty() {
                    return Err(invalid_tray_config("icon file path must not be empty"));
                }
                if path.as_os_str().to_string_lossy().contains('\0') {
                    return Err(invalid_tray_config("icon file path must not contain NUL"));
                }
            }
        }
        Ok(())
    }
}

/// 托盘图标的可变状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    /// 基础 tooltip，不含未读数后缀。
    pub tooltip: String,
    /// 当前未读数。
    pub unread: u32,
    /// `NOTIFYICONDATAW::uID`。
    pub icon_id: u32,
    /// 回调消息。
    pub callback_message: u32,
}

impl TrayState {
    /// 实际写入 `szTip` 的文本：基础 tooltip 加上 ` (N)` 后缀（未读数为 0 时无后缀），
    /// 并按 127 个 UTF-16 码元截断。
    pub fn effective_tooltip(&self) -> String {
        compose_tooltip(&self.tooltip, self.unread)
    }
}

/// 托盘回调事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// 左键单击（版本 4 的 `NIN_SELECT`/`NIN_KEYSELECT`，或旧版 `WM_LBUTTONUP`）。
    Click,
    /// 左键双击（仅旧版回调消息会发送）。
    DoubleClick,
    /// 右键菜单请求（版本 4 的 `WM_CONTEXTMENU`，或旧版 `WM_RBUTTONUP`）。
    ContextMenu,
    /// 用户点击了气泡通知（若调用方用该图标显示过气泡）。
    BalloonClicked,
    /// 气泡通知超时。
    BalloonTimeout,
    /// 托盘提示弹出。
    PopupOpen,
    /// 托盘提示收起。
    PopupClose,
    /// 其他事件代码。
    Unknown(u32),
}

impl TrayEvent {
    /// 从宿主窗口收到的回调消息 `lParam` 解码事件。
    ///
    /// 使用 `NOTIFYICON_VERSION_4` 时 `lParam` 低 16 位是事件代码、高 16 位是图标 ID；
    /// 本函数只解码低 16 位，因此要求同一窗口的回调消息只属于一个托盘图标。
    pub fn from_callback(lparam: isize) -> Self {
        let code = (lparam as usize & 0xFFFF) as u32;
        match code {
            NIN_SELECT_CODE | NIN_KEYSELECT_CODE | WM_LBUTTONUP_CODE => Self::Click,
            WM_LBUTTONDBLCLK_CODE => Self::DoubleClick,
            WM_CONTEXTMENU_CODE | WM_RBUTTONUP_CODE => Self::ContextMenu,
            NIN_BALLOONUSERCLICK_CODE => Self::BalloonClicked,
            NIN_BALLOONTIMEOUT_CODE => Self::BalloonTimeout,
            NIN_POPUPOPEN_CODE => Self::PopupOpen,
            NIN_POPUPCLOSE_CODE => Self::PopupClose,
            other => Self::Unknown(other),
        }
    }
}

/// 菜单项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItem {
    /// 命令 ID；必须在 `1..=0xEFFF`，且在同一个菜单内唯一。
    pub id: u32,
    /// 菜单文本；支持 `&` 助记符。
    pub label: String,
    /// 是否可用。
    pub enabled: bool,
    /// 是否显示勾选。
    pub checked: bool,
}

/// 菜单条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuEntry {
    /// 可点击菜单项。
    Item(TrayMenuItem),
    /// 分隔线。
    Separator,
}

/// 托盘右键菜单描述。
///
/// 这是与平台无关的纯数据；[`TrayService::show_menu`] 在 Windows 上把它转换成原生弹出菜单。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayMenu {
    entries: Vec<TrayMenuEntry>,
}

impl TrayMenu {
    /// 空菜单；空菜单在 [`TrayMenu::validate`] 中会被拒绝。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一个可用、未勾选的菜单项。
    pub fn item(mut self, id: u32, label: impl Into<String>) -> Self {
        self.entries.push(TrayMenuEntry::Item(TrayMenuItem {
            id,
            label: label.into(),
            enabled: true,
            checked: false,
        }));
        self
    }

    /// 追加一个带勾选状态的菜单项。
    pub fn checked_item(mut self, id: u32, label: impl Into<String>, checked: bool) -> Self {
        self.entries.push(TrayMenuEntry::Item(TrayMenuItem {
            id,
            label: label.into(),
            enabled: true,
            checked,
        }));
        self
    }

    /// 追加一个禁用的菜单项。
    pub fn disabled_item(mut self, id: u32, label: impl Into<String>) -> Self {
        self.entries.push(TrayMenuEntry::Item(TrayMenuItem {
            id,
            label: label.into(),
            enabled: false,
            checked: false,
        }));
        self
    }

    /// 追加分隔线。
    pub fn separator(mut self) -> Self {
        self.entries.push(TrayMenuEntry::Separator);
        self
    }

    /// 菜单条目。
    pub fn entries(&self) -> &[TrayMenuEntry] {
        &self.entries
    }

    /// 校验菜单结构：至少一个菜单项、至多 128 条、ID 在 `1..=0xEFFF` 且唯一、标签非空且
    /// 不含控制字符/不超过 256 个 UTF-16 码元、分隔线不能位于开头/结尾或连续出现。
    ///
    /// # 错误
    ///
    /// 任一约束不满足时返回 [`PlatformError::InvalidTrayConfig`]。
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.entries.is_empty() {
            return Err(invalid_tray_config("menu must contain at least one item"));
        }
        if self.entries.len() > MAX_MENU_ENTRIES {
            return Err(invalid_tray_config(format!(
                "menu must contain at most {MAX_MENU_ENTRIES} entries"
            )));
        }
        let mut ids = HashSet::with_capacity(self.entries.len());
        let mut previous_was_separator = true;
        let mut item_count = 0usize;
        for entry in &self.entries {
            match entry {
                TrayMenuEntry::Separator => {
                    if previous_was_separator {
                        return Err(invalid_tray_config(
                            "menu must not start with or repeat separators",
                        ));
                    }
                    previous_was_separator = true;
                }
                TrayMenuEntry::Item(item) => {
                    item_count += 1;
                    if item.id == 0 || item.id > MAX_MENU_ID {
                        return Err(invalid_tray_config(format!(
                            "menu item id must be in 1..={MAX_MENU_ID}, got {}",
                            item.id
                        )));
                    }
                    if !ids.insert(item.id) {
                        return Err(invalid_tray_config(format!(
                            "duplicate menu item id {}",
                            item.id
                        )));
                    }
                    validate_menu_label(&item.label)?;
                    previous_was_separator = false;
                }
            }
        }
        if previous_was_separator {
            return Err(invalid_tray_config("menu must not end with a separator"));
        }
        if item_count == 0 {
            return Err(invalid_tray_config("menu must contain at least one item"));
        }
        Ok(())
    }
}

/// 托盘服务。
///
/// 构造时注册图标；`Drop` 时注销图标并销毁自己拥有的 HICON。服务不拥有宿主窗口，也不创建
/// 消息循环。
#[derive(Debug)]
#[must_use = "dropping the tray service removes the tray icon"]
pub struct TrayService {
    host: TrayHost,
    icon_source: TrayIconSource,
    state: TrayState,
    #[cfg(windows)]
    base_icon: HICON,
    #[cfg(windows)]
    base_icon_owned: bool,
    #[cfg(windows)]
    current_icon: HICON,
    #[cfg(windows)]
    owns_current_icon: bool,
    #[cfg(windows)]
    owning_thread: u32,
    _not_send: PhantomData<*mut ()>,
}

impl TrayService {
    /// 在 `host` 窗口上注册托盘图标。
    ///
    /// 调用方要求：`host` 必须是非空、仍存活的窗口句柄；必须在拥有该窗口的 UI 线程上调用，
    /// 且该线程正在泵送消息。服务不会调用 `CreateWindow`，也不会启动消息循环。
    ///
    /// # 错误
    ///
    /// 配置非法或句柄为空时返回 [`PlatformError::InvalidTrayConfig`]；`LoadImageW`、
    /// `Shell_NotifyIconW` 失败时返回 [`PlatformError::Os`]；非 Windows 返回
    /// [`PlatformError::Unsupported`]。
    pub fn new(host: TrayHost, config: TrayConfig) -> Result<Self, PlatformError> {
        config.validate()?;
        if host.is_null() {
            return Err(invalid_tray_config("host window handle must not be null"));
        }
        create_service(host, config)
    }

    /// 宿主窗口句柄。
    pub fn host(&self) -> TrayHost {
        self.host
    }

    /// 当前状态快照。
    pub fn state(&self) -> &TrayState {
        &self.state
    }

    /// 基础 tooltip（不含未读后缀）。
    pub fn tooltip(&self) -> &str {
        &self.state.tooltip
    }

    /// 当前未读数。
    pub fn unread(&self) -> u32 {
        self.state.unread
    }

    /// 图标来源。
    pub fn icon_source(&self) -> &TrayIconSource {
        &self.icon_source
    }

    /// 更新基础 tooltip；未读数后缀由服务自动维护。
    ///
    /// # 错误
    ///
    /// tooltip 非法时返回 [`PlatformError::InvalidTrayConfig`]；非 UI 线程返回
    /// [`PlatformError::TrayThreadMismatch`]；`Shell_NotifyIconW` 失败返回
    /// [`PlatformError::Os`]；非 Windows 返回 [`PlatformError::Unsupported`]。
    pub fn set_tooltip(&mut self, tooltip: impl Into<String>) -> Result<(), PlatformError> {
        let tooltip = tooltip.into();
        validate_tooltip(&tooltip)?;
        self.apply_tooltip(tooltip)
    }

    /// 设置未读数：更新 tooltip 后缀并重新合成角标图标（0 表示恢复基础图标）。
    ///
    /// # 错误
    ///
    /// 非 UI 线程、图标合成失败或 `Shell_NotifyIconW` 失败时返回错误，且不改变已生效状态；
    /// 非 Windows 返回 [`PlatformError::Unsupported`]。
    pub fn set_unread(&mut self, unread: u32) -> Result<(), PlatformError> {
        self.apply_unread(unread)
    }

    /// Explorer 重启（`TaskbarCreated`）后重新注册图标。
    ///
    /// 调用方必须自行监听 `RegisterWindowMessageW("TaskbarCreated")`；本模块不会注册该消息，
    /// 也不会自动重试。
    ///
    /// # 错误
    ///
    /// 非 UI 线程或 `Shell_NotifyIconW` 失败时返回错误；非 Windows 返回
    /// [`PlatformError::Unsupported`]。
    pub fn re_register(&mut self) -> Result<(), PlatformError> {
        self.re_register_impl()
    }

    /// 在光标位置弹出原生右键菜单，阻塞直到用户选择或取消。
    ///
    /// 必须在 UI 线程调用；`TrackPopupMenuEx` 会运行自己的模态消息循环。返回被选中的命令
    /// ID；取消或菜单未能返回命令时返回 `Ok(None)`。
    ///
    /// # 错误
    ///
    /// 菜单非法时返回 [`PlatformError::InvalidTrayConfig`]；非 UI 线程返回
    /// [`PlatformError::TrayThreadMismatch`]；创建/追加菜单或 `GetCursorPos` 失败返回
    /// [`PlatformError::Os`]；非 Windows 返回 [`PlatformError::Unsupported`]。
    pub fn show_menu(&mut self, menu: &TrayMenu) -> Result<Option<u32>, PlatformError> {
        menu.validate()?;
        self.show_menu_impl(menu)
    }

    #[cfg(windows)]
    fn ensure_ui_thread(&self) -> Result<(), PlatformError> {
        // SAFETY: `GetCurrentThreadId` has no preconditions and cannot fail.
        if unsafe { GetCurrentThreadId() } != self.owning_thread {
            return Err(PlatformError::TrayThreadMismatch);
        }
        Ok(())
    }

    #[cfg(windows)]
    fn apply_tooltip(&mut self, tooltip: String) -> Result<(), PlatformError> {
        self.ensure_ui_thread()?;
        let mut next = self.state.clone();
        next.tooltip = tooltip;
        send_tooltip(self.host, &next)?;
        self.state = next;
        Ok(())
    }

    #[cfg(not(windows))]
    fn apply_tooltip(&mut self, _tooltip: String) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("tray icon (Windows only)"))
    }

    #[cfg(windows)]
    fn apply_unread(&mut self, unread: u32) -> Result<(), PlatformError> {
        self.ensure_ui_thread()?;
        let mut next = self.state.clone();
        next.unread = unread;
        let (icon, owns_icon) = match render_badge_icon(self.base_icon, unread)? {
            Some(icon) => (icon, true),
            None => (self.base_icon, false),
        };
        let mut data = notify_data(self.host, &next);
        data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = icon;
        write_wide(&mut data.szTip, &next.effective_tooltip());
        // SAFETY: `data` identifies the icon registered by this service and `icon` is a valid
        // HICON (base icon or freshly composed icon) that stays alive for the call.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } == 0 {
            let err = last_os_error("Shell_NotifyIconW(NIM_MODIFY)");
            // SAFETY: the new icon is owned by us and was never registered; destroy it now.
            if owns_icon {
                unsafe {
                    DestroyIcon(icon);
                }
            }
            return Err(err);
        }
        // SAFETY: the previous owned icon is no longer registered and is not the base icon.
        if self.owns_current_icon {
            unsafe {
                DestroyIcon(self.current_icon);
            }
        }
        self.current_icon = icon;
        self.owns_current_icon = owns_icon;
        self.state = next;
        Ok(())
    }

    #[cfg(not(windows))]
    fn apply_unread(&mut self, _unread: u32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("tray icon (Windows only)"))
    }

    #[cfg(windows)]
    fn re_register_impl(&mut self) -> Result<(), PlatformError> {
        self.ensure_ui_thread()?;
        let mut data = notify_data(self.host, &self.state);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = self.current_icon;
        write_wide(&mut data.szTip, &self.state.effective_tooltip());
        // SAFETY: `data` is fully initialized and describes the icon owned by this service.
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
            return Err(last_os_error("Shell_NotifyIconW(NIM_ADD)"));
        }
        let mut version = notify_data(self.host, &self.state);
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `version` carries the same hWnd/uID as the icon just added.
        if unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) } == 0 {
            let err = last_os_error("Shell_NotifyIconW(NIM_SETVERSION)");
            let mut remove = notify_data(self.host, &self.state);
            remove.uFlags = 0;
            // SAFETY: best-effort rollback of the icon added above.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &remove) };
            return Err(err);
        }
        // NIF_SHOWTIP is only honoured in version 4, so apply the tooltip again after setting the
        // version; otherwise the standard tooltip may never appear.
        if let Err(err) = send_tooltip(self.host, &self.state) {
            let mut remove = notify_data(self.host, &self.state);
            remove.uFlags = 0;
            // SAFETY: best-effort rollback of the icon added above.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &remove) };
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn re_register_impl(&mut self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("tray icon (Windows only)"))
    }

    #[cfg(windows)]
    fn show_menu_impl(&mut self, menu: &TrayMenu) -> Result<Option<u32>, PlatformError> {
        self.ensure_ui_thread()?;
        // SAFETY: `CreatePopupMenu` has no preconditions; a null return means failure.
        let hmenu = unsafe { CreatePopupMenu() };
        if hmenu.is_null() {
            return Err(last_os_error("CreatePopupMenu"));
        }
        let result = self.populate_and_track(hmenu, menu);
        // SAFETY: `hmenu` was created above and is no longer used after this call.
        unsafe {
            DestroyMenu(hmenu);
        }
        result
    }

    #[cfg(windows)]
    fn populate_and_track(
        &self,
        hmenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
        menu: &TrayMenu,
    ) -> Result<Option<u32>, PlatformError> {
        for entry in menu.entries() {
            let appended = match entry {
                TrayMenuEntry::Separator => {
                    // SAFETY: appends a separator to a live HMENU created by this function.
                    unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, null()) }
                }
                TrayMenuEntry::Item(item) => {
                    let mut flags = MF_STRING;
                    if !item.enabled {
                        flags |= MF_GRAYED;
                    }
                    if item.checked {
                        flags |= MF_CHECKED;
                    }
                    let label = wide_nul(&item.label);
                    // SAFETY: `label` is NUL-terminated and alive for the call; AppendMenuW
                    // copies the text into the menu.
                    unsafe { AppendMenuW(hmenu, flags, item.id as usize, label.as_ptr()) }
                }
            };
            if appended == 0 {
                return Err(last_os_error("AppendMenuW"));
            }
        }
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: `point` is a valid out-pointer for the duration of the call.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return Err(last_os_error("GetCursorPos"));
        }
        let hwnd = self.host.as_raw() as HWND;
        // SAFETY: best-effort foreground activation so the popup menu dismisses correctly when
        // the user clicks elsewhere; failure does not prevent showing the menu.
        unsafe {
            SetForegroundWindow(hwnd);
        }
        // SAFETY: `hmenu` is a valid menu owned by this function, `hwnd` is the caller-provided
        // live window, and `null()` is the documented optional TPMPARAMS pointer.
        let command = unsafe {
            TrackPopupMenuEx(
                hmenu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                hwnd,
                null(),
            )
        };
        // SAFETY: posting WM_NULL is the documented follow-up to TrackPopupMenuEx; best effort.
        unsafe {
            PostMessageW(hwnd, WM_NULL, 0, 0);
        }
        let command = command as u32;
        Ok((command != 0).then_some(command))
    }

    #[cfg(not(windows))]
    fn show_menu_impl(&mut self, _menu: &TrayMenu) -> Result<Option<u32>, PlatformError> {
        Err(PlatformError::Unsupported("tray icon (Windows only)"))
    }
}

impl Drop for TrayService {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let mut data = notify_data(self.host, &self.state);
            data.uFlags = 0;
            // SAFETY: best-effort unregister of the icon identified by hWnd/uID. The handles are
            // not used after this block.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
                if self.owns_current_icon {
                    DestroyIcon(self.current_icon);
                }
                if self.base_icon_owned {
                    DestroyIcon(self.base_icon);
                }
            }
        }
    }
}

/// 组合实际写入 `szTip` 的文本：`base` + ` (unread)`（未读数为 0 时无后缀），并按
/// [`MAX_TOOLTIP_UTF16`] 截断；截断不会拆分 UTF-16 代理对。
pub fn compose_tooltip(base: &str, unread: u32) -> String {
    let suffix = if unread == 0 {
        String::new()
    } else {
        format!(" ({unread})")
    };
    let suffix_units = suffix.encode_utf16().count();
    if suffix_units >= MAX_TOOLTIP_UTF16 {
        return truncate_utf16(&suffix, MAX_TOOLTIP_UTF16);
    }
    let base = truncate_utf16(base, MAX_TOOLTIP_UTF16 - suffix_units);
    let mut out = String::with_capacity(base.len() + suffix.len());
    out.push_str(&base);
    out.push_str(&suffix);
    out
}

/// 角标上显示的文本：0 为空串，1–9 为数字，≥10 为 `9+`。
///
/// 16px 级托盘图标放不下三位数字，因此不显示 `10`、`99+` 之类的完整计数；完整计数仍在
/// [`TrayState::unread`] 与 tooltip 后缀中。
pub fn unread_badge_label(unread: u32) -> String {
    match unread {
        0 => String::new(),
        1..=9 => unread.to_string(),
        _ => "9+".to_string(),
    }
}

fn invalid_tray_config(message: impl Into<String>) -> PlatformError {
    PlatformError::InvalidTrayConfig(message.into())
}

fn validate_tooltip(tooltip: &str) -> Result<(), PlatformError> {
    if tooltip.is_empty() {
        return Err(invalid_tray_config("tooltip must not be empty"));
    }
    if tooltip.contains('\0') {
        return Err(invalid_tray_config("tooltip must not contain NUL"));
    }
    if tooltip.chars().any(char::is_control) {
        return Err(invalid_tray_config(
            "tooltip must not contain control characters",
        ));
    }
    if tooltip.encode_utf16().count() > MAX_TOOLTIP_UTF16 {
        return Err(invalid_tray_config(format!(
            "tooltip must be at most {MAX_TOOLTIP_UTF16} UTF-16 code units"
        )));
    }
    Ok(())
}

fn validate_menu_label(label: &str) -> Result<(), PlatformError> {
    if label.trim().is_empty() {
        return Err(invalid_tray_config("menu item label must not be empty"));
    }
    if label.contains('\0') {
        return Err(invalid_tray_config("menu item label must not contain NUL"));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid_tray_config(
            "menu item label must not contain control characters",
        ));
    }
    if label.encode_utf16().count() > MAX_MENU_LABEL_UTF16 {
        return Err(invalid_tray_config(format!(
            "menu item label must be at most {MAX_MENU_LABEL_UTF16} UTF-16 code units"
        )));
    }
    Ok(())
}

fn truncate_utf16(text: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

#[cfg(windows)]
fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn last_os_error(operation: &'static str) -> PlatformError {
    // SAFETY: `GetLastError` only reads the calling thread's last error code and has no
    // preconditions; it is called immediately after the failing Win32 call.
    let code = unsafe { GetLastError() };
    PlatformError::Os { operation, code }
}

#[cfg(windows)]
fn write_wide<const N: usize>(dest: &mut [u16; N], text: &str) {
    // `dest` is zero-initialized by the caller; copy at most N - 1 units and keep the NUL.
    let max_units = N.saturating_sub(1);
    let mut written = 0usize;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if written + len > max_units {
            break;
        }
        let mut buf = [0u16; 2];
        for unit in ch.encode_utf16(&mut buf) {
            dest[written] = *unit;
            written += 1;
        }
    }
}

#[cfg(windows)]
fn notify_data(host: TrayHost, state: &TrayState) -> NOTIFYICONDATAW {
    // SAFETY: NOTIFYICONDATAW is a C struct of integers, pointers and fixed arrays; all-zero is
    // a valid initial state and every field used by Shell_NotifyIconW is set below or by caller.
    let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = host.as_raw() as HWND;
    data.uID = state.icon_id;
    data.uCallbackMessage = state.callback_message;
    data
}

#[cfg(windows)]
fn send_tooltip(host: TrayHost, state: &TrayState) -> Result<(), PlatformError> {
    let mut data = notify_data(host, state);
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    write_wide(&mut data.szTip, &state.effective_tooltip());
    // SAFETY: `data` is a fully initialized NOTIFYICONDATAW whose hWnd/uID identify an icon
    // already registered with Shell_NotifyIconW; pointers are null where the flags do not
    // require them.
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } == 0 {
        return Err(last_os_error("Shell_NotifyIconW(NIM_MODIFY)"));
    }
    Ok(())
}

#[cfg(windows)]
fn create_service(host: TrayHost, config: TrayConfig) -> Result<TrayService, PlatformError> {
    // SAFETY: `GetCurrentThreadId` has no preconditions and cannot fail.
    let owning_thread = unsafe { GetCurrentThreadId() };
    // SAFETY: `host` is a caller-provided window handle. `GetWindowThreadProcessId` only reads
    // the handle's thread id and returns 0 for an invalid handle; the out-pointer is null because
    // the process id is not needed.
    let window_thread = unsafe { GetWindowThreadProcessId(host.as_raw() as HWND, null_mut()) };
    if window_thread == 0 {
        return Err(invalid_tray_config(
            "host window handle is not a valid window",
        ));
    }
    if window_thread != owning_thread {
        return Err(PlatformError::TrayThreadMismatch);
    }
    let state = TrayState {
        tooltip: config.tooltip,
        unread: config.unread,
        icon_id: config.icon_id,
        callback_message: config.callback_message,
    };
    let (base_icon, base_icon_owned) = load_icon(&config.icon)?;
    let (current_icon, owns_current_icon) = match render_badge_icon(base_icon, state.unread) {
        Ok(Some(icon)) => (icon, true),
        Ok(None) => (base_icon, false),
        Err(err) => {
            // The base icon was loaded by us; release it if it is owned. Badge composition does
            // not take ownership of the base icon.
            if base_icon_owned {
                // SAFETY: `base_icon` was created by `load_icon` for this call and is unused
                // after this point.
                unsafe {
                    DestroyIcon(base_icon);
                }
            }
            return Err(err);
        }
    };
    let mut data = notify_data(host, &state);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.hIcon = current_icon;
    write_wide(&mut data.szTip, &state.effective_tooltip());
    // SAFETY: `data` is fully initialized; `current_icon` is a valid HICON that stays alive for
    // the call and is either shared or owned by this function.
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
        let err = last_os_error("Shell_NotifyIconW(NIM_ADD)");
        cleanup_icons(base_icon, base_icon_owned, current_icon, owns_current_icon);
        return Err(err);
    }
    let mut version = notify_data(host, &state);
    version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: `version` identifies the icon just added via the same hWnd/uID.
    if unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) } == 0 {
        let err = last_os_error("Shell_NotifyIconW(NIM_SETVERSION)");
        let mut remove = notify_data(host, &state);
        remove.uFlags = 0;
        // SAFETY: best-effort rollback of the icon added above.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &remove) };
        cleanup_icons(base_icon, base_icon_owned, current_icon, owns_current_icon);
        return Err(err);
    }
    // NIF_SHOWTIP is only honoured in version 4, so apply the tooltip again after setting the
    // version; otherwise the standard tooltip may never appear.
    if let Err(err) = send_tooltip(host, &state) {
        let mut remove = notify_data(host, &state);
        remove.uFlags = 0;
        // SAFETY: best-effort rollback of the icon added above.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &remove) };
        cleanup_icons(base_icon, base_icon_owned, current_icon, owns_current_icon);
        return Err(err);
    }
    Ok(TrayService {
        host,
        icon_source: config.icon,
        state,
        base_icon,
        base_icon_owned,
        current_icon,
        owns_current_icon,
        owning_thread,
        _not_send: PhantomData,
    })
}

#[cfg(not(windows))]
fn create_service(_host: TrayHost, _config: TrayConfig) -> Result<TrayService, PlatformError> {
    Err(PlatformError::Unsupported("tray icon (Windows only)"))
}

#[cfg(windows)]
fn cleanup_icons(base: HICON, base_owned: bool, current: HICON, current_owned: bool) {
    // SAFETY: callers pass only handles owned by the failed construction attempt. When no badge
    // was composed, `current == base` and `current_owned == false`, so the base is destroyed once.
    unsafe {
        if current_owned {
            DestroyIcon(current);
        }
        if base_owned {
            DestroyIcon(base);
        }
    }
}

#[cfg(windows)]
fn small_icon_size() -> (i32, i32) {
    // SAFETY: GetSystemMetrics has no preconditions; a non-positive result falls back to 16px.
    let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
    (if cx > 0 { cx } else { 16 }, if cy > 0 { cy } else { 16 })
}

#[cfg(windows)]
fn load_icon(source: &TrayIconSource) -> Result<(HICON, bool), PlatformError> {
    let (cx, cy) = small_icon_size();
    let (handle, owned) = match source {
        TrayIconSource::Stock(stock) => {
            let id = stock.resource_id();
            // SAFETY: for a MAKEINTRESOURCEW-style name, `hinst == null` loads the stock icon
            // from the system; LR_SHARED means the returned handle must not be destroyed.
            let handle = unsafe { LoadImageW(null_mut(), id, IMAGE_ICON, cx, cy, LR_SHARED) };
            (handle, false)
        }
        TrayIconSource::Resource(id) => {
            let name = *id as usize as *const u16;
            // SAFETY: `hinst == null` with a resource ID loads from the module that created the
            // process; LR_SHARED means the returned handle must not be destroyed.
            let handle = unsafe { LoadImageW(null_mut(), name, IMAGE_ICON, cx, cy, LR_SHARED) };
            (handle, false)
        }
        TrayIconSource::File(path) => {
            let wide = wide_nul(&path.as_os_str().to_string_lossy());
            // SAFETY: `wide` is NUL-terminated and alive for the call; the returned handle is
            // owned by us (no LR_SHARED) and destroyed on replacement/drop.
            let handle = unsafe {
                LoadImageW(
                    null_mut(),
                    wide.as_ptr(),
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_LOADFROMFILE,
                )
            };
            (handle, true)
        }
    };
    if handle.is_null() {
        return Err(last_os_error("LoadImageW"));
    }
    Ok((handle as HICON, owned))
}

#[cfg(windows)]
fn render_badge_icon(base_icon: HICON, unread: u32) -> Result<Option<HICON>, PlatformError> {
    if unread == 0 {
        return Ok(None);
    }
    let pixels = icon_pixels(base_icon)?;
    let composed = compose_badge(&pixels.bgra, pixels.size, unread);
    let icon = icon_from_pixels(&composed, pixels.size)?;
    Ok(Some(icon))
}

#[cfg(windows)]
struct IconPixels {
    size: i32,
    bgra: Vec<u8>,
}

#[cfg(windows)]
struct OwnedBitmap(HBITMAP);

#[cfg(windows)]
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this guard owns the bitmap returned by GetIconInfo and deletes it once.
            unsafe {
                DeleteObject(self.0 as HGDIOBJ);
            }
        }
    }
}

#[cfg(windows)]
fn icon_pixels(icon: HICON) -> Result<IconPixels, PlatformError> {
    // SAFETY: `icon` is a valid HICON owned by the service; `info` is a valid out-parameter.
    let info = unsafe {
        let mut info: ICONINFO = zeroed();
        if GetIconInfo(icon, &mut info) == 0 {
            return Err(last_os_error("GetIconInfo"));
        }
        info
    };
    // GetIconInfo creates copies of the bitmaps; the guards delete them even on early return.
    let color = OwnedBitmap(info.hbmColor);
    let mask = OwnedBitmap(info.hbmMask);
    icon_pixels_from_bitmaps(color.0, mask.0)
}

#[cfg(windows)]
fn icon_pixels_from_bitmaps(color: HBITMAP, mask: HBITMAP) -> Result<IconPixels, PlatformError> {
    if color.is_null() {
        return Err(invalid_tray_config("icon has no color bitmap"));
    }
    let mut bitmap: BITMAP = unsafe { zeroed() };
    // SAFETY: `bitmap` is a valid out-buffer of the documented BITMAP size.
    if unsafe {
        GetObjectW(
            color as HGDIOBJ,
            size_of::<BITMAP>() as i32,
            (&mut bitmap as *mut BITMAP).cast(),
        )
    } == 0
    {
        return Err(last_os_error("GetObjectW"));
    }
    let width = bitmap.bmWidth;
    let height = bitmap.bmHeight;
    if width <= 0 || height <= 0 || width != height {
        return Err(invalid_tray_config(format!(
            "unsupported tray icon bitmap dimensions {width}x{height}"
        )));
    }
    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width;
    bmi.bmiHeader.biHeight = -height;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    // SAFETY: `CreateCompatibleDC(null)` creates a memory DC; it is deleted before returning.
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    if dc.is_null() {
        return Err(last_os_error("CreateCompatibleDC"));
    }
    // SAFETY: `pixels` is large enough for width*height 32bpp top-down pixels and `bmi` is valid.
    let lines = unsafe {
        GetDIBits(
            dc,
            color,
            0,
            height as u32,
            pixels.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    // SAFETY: `dc` is no longer used.
    unsafe {
        DeleteDC(dc);
    }
    if lines == 0 {
        return Err(last_os_error("GetDIBits"));
    }
    let has_alpha = pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0);
    if !has_alpha {
        if !mask.is_null() {
            apply_mask(&mut pixels, width, height, mask)?;
        } else {
            // No alpha channel and no mask: treat the whole bitmap as opaque rather than
            // composing the badge over an invisible base icon.
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
    }
    Ok(IconPixels {
        size: width,
        bgra: pixels,
    })
}

#[cfg(windows)]
fn apply_mask(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    mask: HBITMAP,
) -> Result<(), PlatformError> {
    let width = width as usize;
    let height = height as usize;
    let stride = width.div_ceil(32) * 4;
    let mut mask_bits = vec![0u8; stride * height];
    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width as i32;
    bmi.bmiHeader.biHeight = -(height as i32);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 1;
    bmi.bmiHeader.biCompression = BI_RGB;
    // SAFETY: `CreateCompatibleDC(null)` creates a memory DC; it is deleted before returning.
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    if dc.is_null() {
        return Err(last_os_error("CreateCompatibleDC"));
    }
    // SAFETY: `mask_bits` is sized for a top-down 1bpp bitmap with 4-byte aligned rows.
    let lines = unsafe {
        GetDIBits(
            dc,
            mask,
            0,
            height as u32,
            mask_bits.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    // SAFETY: `dc` is no longer used.
    unsafe {
        DeleteDC(dc);
    }
    if lines == 0 {
        return Err(last_os_error("GetDIBits"));
    }
    for y in 0..height {
        for x in 0..width {
            let byte = mask_bits[y * stride + x / 8];
            let transparent = (byte >> (7 - (x % 8))) & 1 == 1;
            pixels[(y * width + x) * 4 + 3] = if transparent { 0 } else { 255 };
        }
    }
    Ok(())
}

#[cfg(windows)]
fn icon_from_pixels(pixels: &[u8], size: i32) -> Result<HICON, PlatformError> {
    if size <= 0 {
        return Err(invalid_tray_config(
            "composed badge pixel buffer has an unexpected size",
        ));
    }
    let expected = (size as usize) * (size as usize) * 4;
    if pixels.len() != expected {
        return Err(invalid_tray_config(
            "composed badge pixel buffer has an unexpected size",
        ));
    }
    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = size;
    bmi.bmiHeader.biHeight = -size;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    // SAFETY: `CreateCompatibleDC(null)` creates a memory DC; it is deleted before returning.
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    if dc.is_null() {
        return Err(last_os_error("CreateCompatibleDC"));
    }
    let mut bits: *mut std::ffi::c_void = null_mut();
    // SAFETY: `bmi` is valid and `bits` is a valid out-pointer; the returned bitmap and pixel
    // buffer stay alive until `color` is deleted below.
    let color = unsafe { CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if color.is_null() || bits.is_null() {
        let err = last_os_error("CreateDIBSection");
        // SAFETY: `dc` is no longer used.
        unsafe {
            DeleteDC(dc);
        }
        return Err(err);
    }
    // SAFETY: `bits` points to `pixels.len()` writable bytes owned by the DIB section, and the
    // source and destination do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
    }
    // With a 32bpp color bitmap the alpha channel is used, but initialize the mask to all zeros
    // explicitly so no uninitialized bits can leak into the icon's transparency.
    let mask_stride = (size as usize).div_ceil(32) * 4;
    let mask_bits = vec![0u8; mask_stride * size as usize];
    // SAFETY: `mask_bits` provides a zeroed 1bpp top-down mask of the requested dimensions.
    let mask = unsafe { CreateBitmap(size, size, 1, 1, mask_bits.as_ptr().cast()) };
    if mask.is_null() {
        let err = last_os_error("CreateBitmap");
        // SAFETY: clean up the DIB section and DC created above.
        unsafe {
            DeleteObject(color as HGDIOBJ);
            DeleteDC(dc);
        }
        return Err(err);
    }
    let icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    // SAFETY: `icon_info` references the two valid bitmaps above; CreateIconIndirect copies them.
    let icon = unsafe { CreateIconIndirect(&icon_info) };
    let result = if icon.is_null() {
        Err(last_os_error("CreateIconIndirect"))
    } else {
        Ok(icon)
    };
    // SAFETY: CreateIconIndirect has copied the bitmaps; delete our temporary GDI objects.
    unsafe {
        DeleteObject(mask as HGDIOBJ);
        DeleteObject(color as HGDIOBJ);
        DeleteDC(dc);
    }
    result
}

/// 3x5 像素字形（按行从高位到低位，位 2 是左列）。索引 0–9 为数字，10 为 `+`。
#[cfg(windows)]
const GLYPHS: [[u8; 5]; 11] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
    [0b000, 0b010, 0b111, 0b010, 0b000],
];

/// 在 BGRA（自上而下）像素缓冲上合成未读角标。纯内存计算，不接触 GDI。
#[cfg(windows)]
fn compose_badge(base: &[u8], size: i32, unread: u32) -> Vec<u8> {
    let size_usize = size.max(0) as usize;
    if unread == 0 || base.len() != size_usize * size_usize * 4 || size_usize == 0 {
        return base.to_vec();
    }
    let mut out = base.to_vec();
    let s = size as f32;
    let center_x = 0.70 * s;
    let center_y = 0.30 * s;
    let radius = 0.40 * s;
    let scale = (size / 16).max(1);
    let text = unread_badge_label(unread);
    let glyphs: Vec<[u8; 5]> = text
        .chars()
        .filter_map(|ch| match ch {
            '0'..='9' => Some(GLYPHS[(ch as u8 - b'0') as usize]),
            '+' => Some(GLYPHS[10]),
            _ => None,
        })
        .collect();
    let glyph_width = 3 * scale;
    let gap = scale;
    let text_width = if glyphs.is_empty() {
        0
    } else {
        glyphs.len() as i32 * glyph_width + (glyphs.len() as i32 - 1) * gap
    };
    let text_height = 5 * scale;
    let text_left = (center_x - text_width as f32 / 2.0).round() as i32;
    let text_top = (center_y - text_height as f32 / 2.0).round() as i32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - center_x;
            let dy = y as f32 + 0.5 - center_y;
            let distance = (dx * dx + dy * dy).sqrt();
            let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let index = ((y as usize) * size_usize + x as usize) * 4;
            blend_pixel(&mut out[index..index + 4], [0x38, 0x34, 0xD1], coverage);
        }
    }
    for (glyph_index, glyph) in glyphs.iter().enumerate() {
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3i32 {
                if (bits >> (2 - col)) & 1 == 0 {
                    continue;
                }
                let x0 = text_left + glyph_index as i32 * (glyph_width + gap) + col * scale;
                let y0 = text_top + row as i32 * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        let x = x0 + dx;
                        let y = y0 + dy;
                        if x < 0 || y < 0 || x >= size || y >= size {
                            continue;
                        }
                        let index = ((y as usize) * size_usize + x as usize) * 4;
                        blend_pixel(&mut out[index..index + 4], [0xFF, 0xFF, 0xFF], 1.0);
                    }
                }
            }
        }
    }
    out
}

/// 将 BGRA 源色按 `coverage` 叠加到 BGRA 目标像素上（直通 alpha）。
#[cfg(windows)]
fn blend_pixel(dst: &mut [u8], src_bgr: [u8; 3], coverage: f32) {
    let src_alpha = coverage.clamp(0.0, 1.0);
    let dst_alpha = f32::from(dst[3]) / 255.0;
    let out_alpha = src_alpha + dst_alpha * (1.0 - src_alpha);
    if out_alpha <= 0.0 {
        return;
    }
    for (channel, src) in src_bgr.into_iter().enumerate() {
        let dst_value = f32::from(dst[channel]);
        let blended =
            (f32::from(src) * src_alpha + dst_value * dst_alpha * (1.0 - src_alpha)) / out_alpha;
        dst[channel] = blended.round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> TrayConfig {
        TrayConfig::new(TrayIconSource::Stock(StockIcon::Application))
    }

    #[test]
    fn default_config_is_valid_and_uses_documented_defaults() {
        let config = valid_config();
        config.validate().unwrap();
        assert_eq!(config.tooltip(), "Chiron");
        assert_eq!(config.unread(), 0);
        assert_eq!(config.icon_id(), DEFAULT_ICON_ID);
        assert_eq!(config.callback_message(), DEFAULT_CALLBACK_MESSAGE);
    }

    #[test]
    fn rejects_invalid_tooltips() {
        for tooltip in ["", "line\nbreak", "tab\there", "nul\0byte"] {
            assert!(
                matches!(
                    valid_config().with_tooltip(tooltip).validate(),
                    Err(PlatformError::InvalidTrayConfig(_))
                ),
                "tooltip should be rejected: {tooltip:?}"
            );
        }
        let too_long = "a".repeat(MAX_TOOLTIP_UTF16 + 1);
        assert!(matches!(
            valid_config().with_tooltip(too_long).validate(),
            Err(PlatformError::InvalidTrayConfig(_))
        ));
        // 64 个 emoji 是 128 个 UTF-16 码元，必须被拒绝；63 个（126）可以接受。
        let emoji_too_long = "😀".repeat(64);
        assert!(
            valid_config()
                .with_tooltip(emoji_too_long)
                .validate()
                .is_err()
        );
        let emoji_ok = "😀".repeat(63);
        assert!(valid_config().with_tooltip(emoji_ok).validate().is_ok());
    }

    #[test]
    fn rejects_invalid_icon_ids_and_callback_messages() {
        for icon_id in [0, MAX_ICON_ID + 1] {
            assert!(matches!(
                valid_config().with_icon_id(icon_id).validate(),
                Err(PlatformError::InvalidTrayConfig(_))
            ));
        }
        assert!(valid_config().with_icon_id(MAX_ICON_ID).validate().is_ok());
        for message in [0, 0x7FFF, 0xC000, u32::MAX] {
            assert!(matches!(
                valid_config().with_callback_message(message).validate(),
                Err(PlatformError::InvalidTrayConfig(_))
            ));
        }
        assert!(
            valid_config()
                .with_callback_message(WM_APP)
                .validate()
                .is_ok()
        );
        assert!(
            valid_config()
                .with_callback_message(WM_APP_END)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn rejects_invalid_icon_sources() {
        assert!(
            TrayConfig::new(TrayIconSource::Resource(0))
                .validate()
                .is_err()
        );
        assert!(
            TrayConfig::new(TrayIconSource::Resource(1))
                .validate()
                .is_ok()
        );
        assert!(
            TrayConfig::new(TrayIconSource::File(PathBuf::new()))
                .validate()
                .is_err()
        );
        assert!(
            TrayConfig::new(TrayIconSource::File(PathBuf::from("icon.ico")))
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn null_host_is_rejected_before_any_win32_call() {
        let err = TrayService::new(TrayHost::from_raw(0), valid_config()).unwrap_err();
        assert!(matches!(err, PlatformError::InvalidTrayConfig(_)));
        assert!(TrayHost::from_raw(0).is_null());
        assert_eq!(TrayHost::from_raw(42).as_raw(), 42);
    }

    #[cfg(not(windows))]
    #[test]
    fn tray_reports_unsupported_off_windows() {
        let err = TrayService::new(TrayHost::from_raw(1), valid_config()).unwrap_err();
        assert!(matches!(err, PlatformError::Unsupported(_)));
    }

    #[cfg(windows)]
    #[test]
    fn invalid_host_window_is_rejected_before_icon_registration() {
        let err = TrayService::new(TrayHost::from_raw(-1), valid_config()).unwrap_err();
        assert!(matches!(err, PlatformError::InvalidTrayConfig(_)));
    }

    #[test]
    fn tooltip_composition_adds_unread_suffix_and_truncates() {
        assert_eq!(compose_tooltip("Chiron", 0), "Chiron");
        assert_eq!(compose_tooltip("Chiron", 3), "Chiron (3)");
        assert_eq!(compose_tooltip("Chiron", 1_234), "Chiron (1234)");

        let long = "a".repeat(MAX_TOOLTIP_UTF16);
        let with_unread = compose_tooltip(&long, 7);
        assert_eq!(with_unread.encode_utf16().count(), MAX_TOOLTIP_UTF16);
        assert!(with_unread.ends_with(" (7)"));
        assert!(with_unread.starts_with('a'));

        let no_suffix = compose_tooltip(&"a".repeat(MAX_TOOLTIP_UTF16 + 20), 0);
        assert_eq!(no_suffix.encode_utf16().count(), MAX_TOOLTIP_UTF16);
    }

    #[test]
    fn tooltip_truncation_does_not_split_surrogate_pairs() {
        let base = format!("{}😀", "a".repeat(MAX_TOOLTIP_UTF16 - 1));
        let composed = compose_tooltip(&base, 0);
        assert_eq!(composed, "a".repeat(MAX_TOOLTIP_UTF16 - 1));
        assert!(composed.encode_utf16().count() <= MAX_TOOLTIP_UTF16);
        let short = compose_tooltip("😀😀", 0);
        assert_eq!(short, "😀😀");
    }

    #[test]
    fn unread_badge_label_caps_at_nine_plus() {
        assert_eq!(unread_badge_label(0), "");
        assert_eq!(unread_badge_label(1), "1");
        assert_eq!(unread_badge_label(9), "9");
        assert_eq!(unread_badge_label(10), "9+");
        assert_eq!(unread_badge_label(u32::MAX), "9+");
    }

    #[test]
    fn callback_events_decode_version_four_and_legacy_codes() {
        assert_eq!(
            TrayEvent::from_callback(NIN_SELECT_CODE as isize),
            TrayEvent::Click
        );
        assert_eq!(
            TrayEvent::from_callback(NIN_KEYSELECT_CODE as isize),
            TrayEvent::Click
        );
        assert_eq!(
            TrayEvent::from_callback((7u32 << 16 | NIN_SELECT_CODE) as isize),
            TrayEvent::Click
        );
        assert_eq!(
            TrayEvent::from_callback(WM_LBUTTONUP_CODE as isize),
            TrayEvent::Click
        );
        assert_eq!(
            TrayEvent::from_callback(WM_LBUTTONDBLCLK_CODE as isize),
            TrayEvent::DoubleClick
        );
        assert_eq!(
            TrayEvent::from_callback(WM_CONTEXTMENU_CODE as isize),
            TrayEvent::ContextMenu
        );
        assert_eq!(
            TrayEvent::from_callback(WM_RBUTTONUP_CODE as isize),
            TrayEvent::ContextMenu
        );
        assert_eq!(
            TrayEvent::from_callback(NIN_BALLOONUSERCLICK_CODE as isize),
            TrayEvent::BalloonClicked
        );
        assert_eq!(
            TrayEvent::from_callback(NIN_BALLOONTIMEOUT_CODE as isize),
            TrayEvent::BalloonTimeout
        );
        assert_eq!(
            TrayEvent::from_callback(NIN_POPUPOPEN_CODE as isize),
            TrayEvent::PopupOpen
        );
        assert_eq!(
            TrayEvent::from_callback(NIN_POPUPCLOSE_CODE as isize),
            TrayEvent::PopupClose
        );
        assert_eq!(TrayEvent::from_callback(0x1234), TrayEvent::Unknown(0x1234));
    }

    #[test]
    fn valid_menu_passes_validation() {
        let menu = TrayMenu::new()
            .item(1, "Open Chiron")
            .separator()
            .checked_item(2, "Notifications", true)
            .disabled_item(3, "Check for updates");
        menu.validate().unwrap();
        assert_eq!(menu.entries().len(), 4);
    }

    #[test]
    fn rejects_malformed_menus() {
        assert!(matches!(
            TrayMenu::new().validate(),
            Err(PlatformError::InvalidTrayConfig(_))
        ));
        assert!(TrayMenu::new().separator().validate().is_err());
        assert!(TrayMenu::new().item(1, "A").separator().validate().is_err());
        assert!(
            TrayMenu::new()
                .item(1, "A")
                .separator()
                .separator()
                .item(2, "B")
                .validate()
                .is_err()
        );
        for id in [0, MAX_MENU_ID + 1] {
            assert!(TrayMenu::new().item(id, "A").validate().is_err());
        }
        assert!(
            TrayMenu::new()
                .item(1, "A")
                .item(1, "B")
                .validate()
                .is_err()
        );
        for label in ["", "   ", "line\nbreak", "nul\0byte"] {
            assert!(
                TrayMenu::new().item(1, label).validate().is_err(),
                "label should be rejected: {label:?}"
            );
        }
        let too_long = "a".repeat(MAX_MENU_LABEL_UTF16 + 1);
        assert!(TrayMenu::new().item(1, too_long).validate().is_err());
    }

    #[test]
    fn rejects_too_many_menu_entries() {
        let mut menu = TrayMenu::new();
        for id in 1..=(MAX_MENU_ENTRIES as u32 + 1) {
            menu = menu.item(id, "Item");
        }
        assert!(matches!(
            menu.validate(),
            Err(PlatformError::InvalidTrayConfig(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn badge_composition_only_touches_the_badge_region() {
        let size = 16;
        let transparent = vec![0u8; size * size * 4];
        let composed = compose_badge(&transparent, size as i32, 1);
        assert_eq!(composed.len(), transparent.len());
        // 左上角远离角标，保持透明。
        assert_eq!(&composed[..4], &[0, 0, 0, 0]);
        // 角标圆心下方（不在文字区域）应被红色覆盖且不透明。
        let index = (10 * size + 11) * 4;
        assert!(composed[index + 3] > 0);
        assert!(composed[index] < composed[index + 2]);
        // 未读数为 0 时逐字节不变。
        assert_eq!(compose_badge(&transparent, size as i32, 0), transparent);
    }

    #[cfg(windows)]
    #[test]
    fn badge_composition_preserves_opaque_base_pixels_outside_badge() {
        let size = 16;
        let mut base = vec![0u8; size * size * 4];
        for pixel in base.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[10, 20, 30, 255]);
        }
        let composed = compose_badge(&base, size as i32, 42);
        assert_eq!(&composed[..4], &[10, 20, 30, 255]);
        assert_eq!(composed.len(), base.len());
        // 圆心像素变成红色，且 alpha 保持 255。
        let index = (6 * size + 11) * 4;
        assert_eq!(composed[index + 3], 255);
        assert!(composed[index + 2] > composed[index]);
    }

    #[cfg(windows)]
    #[test]
    fn gdi_icon_roundtrips_through_create_icon_and_pixel_extraction() {
        let size = 16;
        let mut pixels = vec![0u8; size * size * 4];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[10, 20, 30, 255]);
        }
        let icon = icon_from_pixels(&pixels, size as i32).unwrap();
        let extracted = icon_pixels(icon).unwrap();
        assert_eq!(extracted.size, size as i32);
        assert_eq!(extracted.bgra, pixels);
        // SAFETY: `icon` was created by `icon_from_pixels` and is not used afterwards.
        unsafe {
            DestroyIcon(icon);
        }
    }

    #[cfg(windows)]
    #[test]
    fn rendered_badge_icon_contains_badge_pixels() {
        let size = 16;
        let mut base = vec![0u8; size * size * 4];
        for pixel in base.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[10, 20, 30, 255]);
        }
        let base_icon = icon_from_pixels(&base, size as i32).unwrap();
        let badge = render_badge_icon(base_icon, 3)
            .unwrap()
            .expect("non-zero unread must render a badge icon");
        let extracted = icon_pixels(badge).unwrap();
        assert_eq!(extracted.size, size as i32);
        let index = (10 * size + 11) * 4;
        assert_eq!(extracted.bgra[index + 3], 255);
        assert!(extracted.bgra[index + 2] > extracted.bgra[index]);
        // SAFETY: both handles are owned by this test and are not used afterwards.
        unsafe {
            DestroyIcon(badge);
            DestroyIcon(base_icon);
        }
    }

    #[cfg(windows)]
    #[test]
    fn stock_icon_loads_and_missing_file_icon_fails() {
        let (icon, owned) = load_icon(&TrayIconSource::Stock(StockIcon::Application)).unwrap();
        assert!(!icon.is_null());
        assert!(!owned, "stock icons are shared and must not be destroyed");

        let temp = tempfile::tempdir().unwrap();
        let missing = TrayIconSource::File(temp.path().join("missing-icon.ico"));
        assert!(matches!(
            load_icon(&missing),
            Err(PlatformError::Os {
                operation: "LoadImageW",
                ..
            })
        ));
    }
}
