//! 全局快捷键（Windows `RegisterHotKey`）的解析、注册与生命周期。
//!
//! 设计约束：
//!
//! - [`Hotkey`] 是纯值类型：显式修饰键 [`Modifiers`] + 显式键码 [`KeyCode`]，解析
//!   不依赖平台，非法规格返回 [`HotkeyError`]，不会静默猜测。
//! - [`HotkeyRegistrar`] 把“真正调用 OS 注册 API”抽象出来。[`RegisteredHotkey`] 负责
//!   注册状态与 `Drop` 注销；测试可注入假注册器，不占用真实系统热键。
//! - [`GlobalHotkey::register`] 在专用 OS 线程上注册并泵送消息循环。热键触发时
//!   `WM_HOTKEY` 被转换成 [`HotkeyEvent`]，通过 [`HotkeyRegistration::events`] 的
//!   mpsc 通道交给调用方；线程退出（[`HotkeyRegistration`] 被丢弃）时在同一线程上
//!   调用 `UnregisterHotKey`。调用方应在 UI 主线程轮询/接收通道，不要阻塞 UI 线程等事件。
//! - `RegisterHotKey` 失败会区分“已被其他程序/本进程占用”（[`HotkeyError::Conflict`]）
//!   与其他 OS 错误；注册失败只会得到 `Err`，不会留下半注册状态。
//! - 非 Windows 平台：[`Hotkey`] 解析仍然可用，真正的全局注册返回
//!   [`HotkeyError::Unsupported`]。
//!
//! 注意：`WM_HOTKEY` 只会投递到调用 `RegisterHotKey` 且拥有消息队列的线程。本模块的
//! 线程消息循环为该线程私有的，调用方无需创建窗口或泵送消息。`MOD_NOREPEAT` 会在
//! 注册时自动附加，长按不会产生连续触发。

use std::fmt;
use std::ops::BitOr;
use std::str::FromStr;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

/// `MOD_ALT`。
pub const MOD_ALT: u32 = 0x0001;
/// `MOD_CONTROL`。
pub const MOD_CONTROL: u32 = 0x0002;
/// `MOD_SHIFT`。
pub const MOD_SHIFT: u32 = 0x0004;
/// `MOD_WIN`。
pub const MOD_WIN: u32 = 0x0008;
/// `MOD_NOREPEAT`：按键按住时不重复触发。
pub const MOD_NOREPEAT: u32 = 0x4000;

/// 注册等待上限；超时后线程会在发现调用方已放弃时自行注销并退出。
pub const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// 默认的“聚焦 Chat”全局快捷键。
pub const DEFAULT_FOCUS_CHAT: &str = "Ctrl+Shift+Space";
/// 默认的 Quick Ask 全局快捷键。
pub const DEFAULT_QUICK_ASK: &str = "Ctrl+Shift+Q";

/// 修饰键位集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u32);

impl Modifiers {
    /// 空集合。
    pub const NONE: Self = Self(0);
    /// Alt。
    pub const ALT: Self = Self(MOD_ALT);
    /// Control。
    pub const CONTROL: Self = Self(MOD_CONTROL);
    /// Shift。
    pub const SHIFT: Self = Self(MOD_SHIFT);
    /// Windows 键。
    pub const WIN: Self = Self(MOD_WIN);

    /// 原始 `MOD_*` 位。
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// 是否包含 `other` 的全部位。
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// 是否没有任何修饰键。
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 并集。
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl fmt::Display for Modifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (flag, name) in [
            (Self::CONTROL, "Ctrl"),
            (Self::ALT, "Alt"),
            (Self::SHIFT, "Shift"),
            (Self::WIN, "Win"),
        ] {
            if self.contains(flag) {
                if !first {
                    f.write_str("+")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// 命名键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NamedKey {
    Space,
    Tab,
    Enter,
    Escape,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Pause,
    PrintScreen,
}

impl NamedKey {
    /// Windows 虚拟键码（`VK_*`）。
    pub const fn virtual_key(self) -> u32 {
        match self {
            Self::Space => 0x20,
            Self::Tab => 0x09,
            Self::Enter => 0x0D,
            Self::Escape => 0x1B,
            Self::Backspace => 0x08,
            Self::Delete => 0x2E,
            Self::Insert => 0x2D,
            Self::Home => 0x24,
            Self::End => 0x23,
            Self::PageUp => 0x21,
            Self::PageDown => 0x22,
            Self::ArrowUp => 0x26,
            Self::ArrowDown => 0x28,
            Self::ArrowLeft => 0x25,
            Self::ArrowRight => 0x27,
            Self::Pause => 0x13,
            Self::PrintScreen => 0x2C,
        }
    }
}

impl fmt::Display for NamedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Space => "Space",
            Self::Tab => "Tab",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
            Self::Backspace => "Backspace",
            Self::Delete => "Delete",
            Self::Insert => "Insert",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::ArrowUp => "Up",
            Self::ArrowDown => "Down",
            Self::ArrowLeft => "Left",
            Self::ArrowRight => "Right",
            Self::Pause => "Pause",
            Self::PrintScreen => "PrintScreen",
        })
    }
}

/// 键码：ASCII 字母/数字、F1–F24 或命名键。
///
/// 只接受键盘上稳定的主区键，避免依赖布局相关的字符键；字母统一大写。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    /// `A`–`Z` 或 `0`–`9`（解析时统一为大写）。
    Char(char),
    /// `F1`–`F24`。
    Function(u8),
    /// 命名键。
    Named(NamedKey),
}

impl KeyCode {
    /// Windows 虚拟键码（`VK_*`）。
    pub const fn virtual_key(self) -> u32 {
        match self {
            Self::Char(character) => character as u32, // ASCII 大写字母/数字的码点等于 VK 码
            Self::Function(number) => 0x70u32.saturating_add(number.saturating_sub(1) as u32),
            Self::Named(key) => key.virtual_key(),
        }
    }
}

impl fmt::Display for KeyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(character) => write!(f, "{character}"),
            Self::Function(number) => write!(f, "F{number}"),
            Self::Named(key) => key.fmt(f),
        }
    }
}

/// 已规范化的全局快捷键：至少一个修饰键 + 一个键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    modifiers: Modifiers,
    key: KeyCode,
}

impl Hotkey {
    /// 构造并校验快捷键；没有修饰键会被拒绝（Windows 的 `RegisterHotKey` 同样要求）。
    pub fn new(modifiers: Modifiers, key: KeyCode) -> Result<Self, HotkeyError> {
        if modifiers.is_empty() {
            return Err(HotkeyError::MissingModifier(format!("{key}")));
        }
        Ok(Self { modifiers, key })
    }

    /// 解析形如 `Ctrl+Shift+Space`、`Alt+F4`、`Win+Shift+S` 的规格（大小写不敏感，
    /// 允许 `+` 两侧空白）。最后一个片段必须是键，之前的片段必须是修饰键。
    pub fn parse(spec: &str) -> Result<Self, HotkeyError> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err(HotkeyError::Empty);
        }
        let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
        if parts.iter().any(|part| part.is_empty()) {
            return Err(HotkeyError::InvalidSyntax(spec.to_owned()));
        }
        if parts.len() == 1 {
            let token = parts[0];
            if parse_modifier(token).is_some() {
                return Err(HotkeyError::MissingKey(spec.to_owned()));
            }
            return Err(HotkeyError::MissingModifier(spec.to_owned()));
        }
        let key_token = parts[parts.len() - 1];
        let mut modifiers = Modifiers::NONE;
        for token in &parts[..parts.len() - 1] {
            let Some(modifier) = parse_modifier(token) else {
                return Err(HotkeyError::UnknownModifier {
                    token: (*token).to_owned(),
                    spec: spec.to_owned(),
                });
            };
            if modifiers.contains(modifier) {
                return Err(HotkeyError::DuplicateModifier {
                    modifier: token.to_ascii_lowercase(),
                    spec: spec.to_owned(),
                });
            }
            modifiers = modifiers | modifier;
        }
        if parse_modifier(key_token).is_some() {
            // Every token was a modifier, so there is no key at the end.
            return Err(HotkeyError::MissingKey(spec.to_owned()));
        }
        let Some(key) = parse_key(key_token) else {
            return Err(HotkeyError::UnknownKey {
                token: key_token.to_owned(),
                spec: spec.to_owned(),
            });
        };
        Self::new(modifiers, key).map_err(|error| match error {
            HotkeyError::MissingModifier(_) => HotkeyError::MissingModifier(spec.to_owned()),
            other => other,
        })
    }

    /// 显式修饰键。
    pub const fn modifiers(self) -> Modifiers {
        self.modifiers
    }

    /// 显式键码。
    pub const fn key(self) -> KeyCode {
        self.key
    }

    /// 传给 `RegisterHotKey` 的修饰键：显式修饰键 + `MOD_NOREPEAT`。
    pub const fn registration_modifiers(self) -> Modifiers {
        self.modifiers.union(Modifiers(MOD_NOREPEAT))
    }

    /// 传给 `RegisterHotKey` 的虚拟键码。
    pub const fn virtual_key(self) -> u32 {
        self.key.virtual_key()
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}+{}", self.modifiers, self.key)
    }
}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        Self::parse(spec)
    }
}

fn parse_modifier(token: &str) -> Option<Modifiers> {
    match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Modifiers::CONTROL),
        "shift" => Some(Modifiers::SHIFT),
        "alt" | "option" => Some(Modifiers::ALT),
        "win" | "windows" | "super" | "meta" => Some(Modifiers::WIN),
        _ => None,
    }
}

fn parse_key(token: &str) -> Option<KeyCode> {
    let upper = token.to_ascii_uppercase();
    let mut chars = upper.chars();
    if let (Some(first), None) = (chars.next(), chars.next()) {
        if first.is_ascii_uppercase() || first.is_ascii_digit() {
            return Some(KeyCode::Char(first));
        }
    }
    if let Some(number) = upper.strip_prefix('F') {
        if let Ok(number) = number.parse::<u8>() {
            if (1..=24).contains(&number) {
                return Some(KeyCode::Function(number));
            }
        }
    }
    let key = match upper.as_str() {
        "SPACE" | "SPACEBAR" => NamedKey::Space,
        "TAB" => NamedKey::Tab,
        "ENTER" | "RETURN" => NamedKey::Enter,
        "ESC" | "ESCAPE" => NamedKey::Escape,
        "BACKSPACE" | "BACK" => NamedKey::Backspace,
        "DELETE" | "DEL" => NamedKey::Delete,
        "INSERT" | "INS" => NamedKey::Insert,
        "HOME" => NamedKey::Home,
        "END" => NamedKey::End,
        "PAGEUP" | "PGUP" => NamedKey::PageUp,
        "PAGEDOWN" | "PGDN" => NamedKey::PageDown,
        "UP" | "ARROWUP" => NamedKey::ArrowUp,
        "DOWN" | "ARROWDOWN" => NamedKey::ArrowDown,
        "LEFT" | "ARROWLEFT" => NamedKey::ArrowLeft,
        "RIGHT" | "ARROWRIGHT" => NamedKey::ArrowRight,
        "PAUSE" => NamedKey::Pause,
        "PRINTSCREEN" | "PRTSC" => NamedKey::PrintScreen,
        _ => return None,
    };
    Some(KeyCode::Named(key))
}

/// 快捷键解析、注册与注销错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyError {
    /// 规格为空。
    #[error("hotkey specification is empty")]
    Empty,
    /// 只有修饰键，缺少键。
    #[error("hotkey '{0}' is missing a key")]
    MissingKey(String),
    /// 只有键，缺少修饰键；或修饰键集合为空。
    #[error("hotkey '{0}' must include at least one modifier (Ctrl/Alt/Shift/Win)")]
    MissingModifier(String),
    /// 存在空片段（例如 `Ctrl++A` 或尾随 `+`）。
    #[error("hotkey specification '{0}' has invalid syntax")]
    InvalidSyntax(String),
    /// 未知的修饰键名。
    #[error("unknown hotkey modifier '{token}' in '{spec}'")]
    UnknownModifier {
        /// 未知片段。
        token: String,
        /// 原始规格。
        spec: String,
    },
    /// 同一个修饰键出现多次。
    #[error("duplicate hotkey modifier '{modifier}' in '{spec}'")]
    DuplicateModifier {
        /// 重复的修饰键（小写）。
        modifier: String,
        /// 原始规格。
        spec: String,
    },
    /// 未知或不支持的键名。
    #[error("unknown or unsupported hotkey key '{token}' in '{spec}'")]
    UnknownKey {
        /// 未知片段。
        token: String,
        /// 原始规格。
        spec: String,
    },
    /// 热键 id 必须为正数。
    #[error("hotkey id must be greater than zero")]
    InvalidId,
    /// 热键已被其他线程/进程占用。
    #[error("global hotkey {hotkey} is already registered (Windows error {code})")]
    Conflict {
        /// 快捷键文本。
        hotkey: String,
        /// OS 错误码。
        code: u32,
    },
    /// `RegisterHotKey` 返回其他失败。
    #[error("failed to register global hotkey {hotkey} (Windows error {code})")]
    RegisterFailed {
        /// 快捷键文本。
        hotkey: String,
        /// OS 错误码。
        code: u32,
    },
    /// `UnregisterHotKey` 失败。
    #[error("failed to unregister global hotkey {hotkey} (Windows error {code})")]
    UnregisterFailed {
        /// 快捷键文本。
        hotkey: String,
        /// OS 错误码。
        code: u32,
    },
    /// 无法启动热键线程。
    #[error("failed to start the global hotkey thread: {0}")]
    ThreadSpawn(String),
    /// 热键线程没有在时限内报告注册结果。
    #[error("the global hotkey thread did not report its registration within the timeout")]
    RegistrationTimeout,
    /// 当前平台不支持全局热键。
    #[error("global hotkeys are not supported on this platform")]
    Unsupported,
}

/// 一次热键触发的通知。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyEvent {
    /// 注册时使用的 id。
    pub id: i32,
    /// 触发时对应的快捷键。
    pub hotkey: Hotkey,
}

/// 可注入的 OS 注册器抽象。
///
/// 真实实现为 Windows 的 `RegisterHotKey`/`UnregisterHotKey`；测试用假实现记录调用并
/// 注入失败，不占用系统热键。
pub trait HotkeyRegistrar {
    /// 注册 `id` 对应的快捷键。失败时不得留下已注册状态。
    fn register(&mut self, id: i32, hotkey: &Hotkey) -> Result<(), HotkeyError>;
    /// 注销 `id` 对应的快捷键。
    fn unregister(&mut self, id: i32) -> Result<(), HotkeyError>;
}

/// 一个已注册快捷键的所有权守卫。
///
/// 创建成功即表示注册成功；`Drop` 时若仍处于激活状态会调用一次
/// [`HotkeyRegistrar::unregister`]。显式注销失败时保持激活，`Drop` 会再尝试一次，
/// 不会把失败伪装成成功。
#[derive(Debug)]
pub struct RegisteredHotkey<R: HotkeyRegistrar> {
    registrar: R,
    id: i32,
    hotkey: Hotkey,
    active: bool,
}

impl<R: HotkeyRegistrar> RegisteredHotkey<R> {
    /// 通过注册器注册并返回守卫。
    pub fn register(mut registrar: R, id: i32, hotkey: Hotkey) -> Result<Self, HotkeyError> {
        if id <= 0 {
            return Err(HotkeyError::InvalidId);
        }
        registrar.register(id, &hotkey)?;
        Ok(Self {
            registrar,
            id,
            hotkey,
            active: true,
        })
    }

    /// 注册 id。
    pub const fn id(&self) -> i32 {
        self.id
    }

    /// 快捷键。
    pub const fn hotkey(&self) -> Hotkey {
        self.hotkey
    }

    /// 是否仍处于已注册状态。
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// 只读访问底层注册器（诊断/测试用）。
    pub const fn registrar(&self) -> &R {
        &self.registrar
    }

    /// 显式注销；重复调用是幂等的。失败时保持激活并返回错误。
    pub fn unregister(&mut self) -> Result<(), HotkeyError> {
        if !self.active {
            return Ok(());
        }
        self.registrar.unregister(self.id)?;
        self.active = false;
        Ok(())
    }
}

impl<R: HotkeyRegistrar> Drop for RegisteredHotkey<R> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.registrar.unregister(self.id);
            self.active = false;
        }
    }
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::mem::zeroed;
    use std::ptr::null_mut;
    use std::sync::mpsc::{self, Sender, SyncSender};
    use std::thread::{self, JoinHandle};

    use windows_sys::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY, WM_QUIT,
    };

    /// 真实 Windows 注册器。必须在将要接收 `WM_HOTKEY` 的线程上创建/调用。
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Win32Registrar;

    impl HotkeyRegistrar for Win32Registrar {
        fn register(&mut self, id: i32, hotkey: &Hotkey) -> Result<(), HotkeyError> {
            // SAFETY: null HWND associates the hotkey with the calling thread's message queue,
            // which is exactly what `GlobalHotkey`'s dedicated loop pumps.
            let registered = unsafe {
                RegisterHotKey(
                    null_mut(),
                    id,
                    hotkey.registration_modifiers().bits(),
                    hotkey.virtual_key(),
                )
            };
            if registered != 0 {
                return Ok(());
            }
            // SAFETY: GetLastError has no preconditions; read immediately after the failure.
            let code = unsafe { GetLastError() };
            if code == ERROR_HOTKEY_ALREADY_REGISTERED {
                Err(HotkeyError::Conflict {
                    hotkey: hotkey.to_string(),
                    code,
                })
            } else {
                Err(HotkeyError::RegisterFailed {
                    hotkey: hotkey.to_string(),
                    code,
                })
            }
        }

        fn unregister(&mut self, id: i32) -> Result<(), HotkeyError> {
            // SAFETY: null HWND unregisters the hotkey owned by the calling thread. The guard
            // drops on the same thread that registered it.
            let unregistered = unsafe { UnregisterHotKey(null_mut(), id) };
            if unregistered != 0 {
                return Ok(());
            }
            // SAFETY: read immediately after the failed call.
            let code = unsafe { GetLastError() };
            Err(HotkeyError::UnregisterFailed {
                hotkey: format!("id {id}"),
                code,
            })
        }
    }

    /// 热键线程句柄；`Drop` 会投递 `WM_QUIT` 并等待线程注销热键。
    #[derive(Debug)]
    pub struct GlobalHotkey {
        id: i32,
        hotkey: Hotkey,
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
    }

    /// 已启动的热键注册；`events` 接收触发通知，句柄丢弃时自动注销。
    #[derive(Debug)]
    pub struct HotkeyRegistration {
        /// 注册的快捷键。
        pub hotkey: Hotkey,
        /// 触发事件通道；接收端被丢弃后，下一次触发或句柄丢弃会让线程退出。
        pub events: Receiver<HotkeyEvent>,
        handle: Option<GlobalHotkey>,
    }

    impl HotkeyRegistration {
        /// 注册 id。
        pub fn id(&self) -> i32 {
            self.handle.as_ref().map_or(0, |handle| handle.id)
        }

        /// 非阻塞读取一次触发事件。
        pub fn try_recv(&self) -> Result<HotkeyEvent, TryRecvError> {
            self.events.try_recv()
        }

        /// 最多等待 `timeout` 读取一次触发事件；适合后台线程或测试。
        pub fn recv_timeout(&self, timeout: Duration) -> Result<HotkeyEvent, RecvTimeoutError> {
            self.events.recv_timeout(timeout)
        }

        /// 立即停止线程并注销热键；等待线程退出。重复调用是幂等的。
        pub fn shutdown(&mut self) {
            if let Some(mut handle) = self.handle.take() {
                handle.shutdown();
            }
        }
    }

    impl Drop for HotkeyRegistration {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl GlobalHotkey {
        /// 在专用线程上注册全局热键并启动消息循环。
        ///
        /// 成功返回时注册已生效；失败返回具体错误且线程已回收（或已放弃等待的线程会自行
        /// 注销后退出）。每个注册拥有独立的消息线程与 id 空间，因此可注册多个快捷键。
        pub fn register(id: i32, hotkey: Hotkey) -> Result<HotkeyRegistration, HotkeyError> {
            if id <= 0 {
                return Err(HotkeyError::InvalidId);
            }
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, HotkeyError>>(1);
            let (event_tx, event_rx) = mpsc::channel::<HotkeyEvent>();
            let thread = thread::Builder::new()
                .name(format!("chiron-hotkey-{id}"))
                .spawn(move || hotkey_thread(id, hotkey, event_tx, ready_tx))
                .map_err(|error| HotkeyError::ThreadSpawn(error.to_string()))?;

            match ready_rx.recv_timeout(REGISTRATION_TIMEOUT) {
                Ok(Ok(thread_id)) => Ok(HotkeyRegistration {
                    hotkey,
                    events: event_rx,
                    handle: Some(GlobalHotkey {
                        id,
                        hotkey,
                        thread_id,
                        thread: Some(thread),
                    }),
                }),
                Ok(Err(error)) => {
                    let _ = thread.join();
                    Err(error)
                }
                Err(_) => {
                    // The caller stops waiting. Dropping the ready channel makes a late send
                    // fail, after which the worker unregisters itself on its own thread.
                    drop(thread);
                    Err(HotkeyError::RegistrationTimeout)
                }
            }
        }

        /// 正在注册的快捷键。
        pub const fn hotkey(&self) -> Hotkey {
            self.hotkey
        }

        /// 停止消息循环并在创建线程上注销热键；可重复调用。
        pub fn shutdown(&mut self) {
            let Some(thread) = self.thread.take() else {
                return;
            };
            // SAFETY: posting WM_QUIT to our own still-running worker thread is safe; if the
            // thread already exited the call simply fails.
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            let _ = thread.join();
        }
    }

    impl Drop for GlobalHotkey {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn hotkey_thread(
        id: i32,
        hotkey: Hotkey,
        events: Sender<HotkeyEvent>,
        ready: SyncSender<Result<u32, HotkeyError>>,
    ) {
        // Force creation of this thread's message queue before RegisterHotKey/PostThreadMessage.
        // SAFETY: MSG is a plain C struct; zeroing is a valid initial state and the out-pointer
        // is valid for the duration of the call.
        let mut message: MSG = unsafe { zeroed() };
        unsafe {
            PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
        }

        let _registration = match RegisteredHotkey::register(Win32Registrar, id, hotkey) {
            Ok(registration) => registration,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        // SAFETY: GetCurrentThreadId has no preconditions.
        let thread_id = unsafe { GetCurrentThreadId() };
        if ready.send(Ok(thread_id)).is_err() {
            return;
        }

        loop {
            // SAFETY: `message` is a valid out-pointer; null hwnd receives all messages for this
            // thread and 0..0 disables filtering.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result == 0 || result == -1 {
                break;
            }
            if message.message == WM_HOTKEY && message.wParam as i32 == id {
                if events.send(HotkeyEvent { id, hotkey }).is_err() {
                    break;
                }
            }
        }
        // `_registration` drops here, on the creating thread, releasing the OS hotkey.
    }
}

#[cfg(windows)]
pub use windows_backend::{GlobalHotkey, HotkeyRegistration, Win32Registrar};

/// 非 Windows 上的显式不支持句柄；保留与 Windows 一致的 API 形态。
#[cfg(not(windows))]
#[derive(Debug)]
pub struct GlobalHotkey {
    hotkey: Hotkey,
}

#[cfg(not(windows))]
impl GlobalHotkey {
    /// 非 Windows 一律返回 [`HotkeyError::Unsupported`]。
    pub fn register(id: i32, _hotkey: Hotkey) -> Result<HotkeyRegistration, HotkeyError> {
        let _ = id;
        Err(HotkeyError::Unsupported)
    }

    /// 正在注册的快捷键。
    pub const fn hotkey(&self) -> Hotkey {
        self.hotkey
    }

    /// 没有可停止的后端。
    pub fn shutdown(&mut self) {}
}

/// 非 Windows 上的注册结果占位类型；不可能由 [`GlobalHotkey::register`] 成功构造。
#[cfg(not(windows))]
#[derive(Debug)]
pub struct HotkeyRegistration {
    /// 注册的快捷键。
    pub hotkey: Hotkey,
    /// 永远不会收到事件的通道（保留字段以保持跨平台 API 一致）。
    pub events: Receiver<HotkeyEvent>,
    handle: Option<GlobalHotkey>,
}

#[cfg(not(windows))]
impl HotkeyRegistration {
    /// 注册 id。
    pub fn id(&self) -> i32 {
        self.handle.as_ref().map_or(0, |_| 0)
    }

    /// 非 Windows 上不会成功注册。
    pub fn try_recv(&self) -> Result<HotkeyEvent, TryRecvError> {
        self.events.try_recv()
    }

    /// 非 Windows 上不会成功注册。
    pub fn recv_timeout(&self, timeout: Duration) -> Result<HotkeyEvent, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// 没有后端需要停止。
    pub fn shutdown(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, Default)]
    struct FakeState {
        log: Vec<String>,
        register_error: Option<HotkeyError>,
        unregister_error: Option<HotkeyError>,
    }

    #[derive(Debug, Clone, Default)]
    struct FakeRegistrar {
        state: Rc<RefCell<FakeState>>,
    }

    impl FakeRegistrar {
        fn log(&self) -> Vec<String> {
            self.state.borrow().log.clone()
        }

        fn with_register_error(error: HotkeyError) -> Self {
            let registrar = Self::default();
            registrar.state.borrow_mut().register_error = Some(error);
            registrar
        }

        fn with_unregister_error(error: HotkeyError) -> Self {
            let registrar = Self::default();
            registrar.state.borrow_mut().unregister_error = Some(error);
            registrar
        }

        fn clear_unregister_error(&self) {
            self.state.borrow_mut().unregister_error = None;
        }
    }

    impl HotkeyRegistrar for FakeRegistrar {
        fn register(&mut self, id: i32, hotkey: &Hotkey) -> Result<(), HotkeyError> {
            let mut state = self.state.borrow_mut();
            state.log.push(format!("register {id} {hotkey}"));
            match state.register_error.clone() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn unregister(&mut self, id: i32) -> Result<(), HotkeyError> {
            let mut state = self.state.borrow_mut();
            state.log.push(format!("unregister {id}"));
            match state.unregister_error.clone() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    fn hotkey(spec: &str) -> Hotkey {
        Hotkey::parse(spec).expect("valid hotkey")
    }

    #[test]
    fn default_shortcuts_parse_and_are_canonical() {
        assert_eq!(hotkey(DEFAULT_FOCUS_CHAT).to_string(), "Ctrl+Shift+Space");
        assert_eq!(hotkey(DEFAULT_QUICK_ASK).to_string(), "Ctrl+Shift+Q");
    }

    #[test]
    fn parse_modifiers_and_virtual_key_are_explicit() {
        let parsed = Hotkey::parse("  ctrl + SHIFT + space ").expect("valid hotkey");
        assert!(parsed.modifiers().contains(Modifiers::CONTROL));
        assert!(parsed.modifiers().contains(Modifiers::SHIFT));
        assert!(!parsed.modifiers().contains(Modifiers::ALT));
        assert_eq!(
            parsed.key(),
            KeyCode::Named(NamedKey::Space),
            "Space must map to the named virtual key, not a layout character"
        );
        assert_eq!(parsed.virtual_key(), 0x20);
        assert_eq!(parsed.to_string(), "Ctrl+Shift+Space");
        assert!(
            parsed
                .registration_modifiers()
                .contains(Modifiers(MOD_NOREPEAT))
        );
        assert_eq!(
            parsed.registration_modifiers().bits() & MOD_NOREPEAT,
            MOD_NOREPEAT
        );
    }

    #[test]
    fn parse_supports_letters_digits_function_and_named_keys() {
        assert_eq!(hotkey("Alt+F4").virtual_key(), 0x73);
        assert_eq!(hotkey("Ctrl+F24").virtual_key(), 0x87);
        assert_eq!(hotkey("Win+Shift+s").virtual_key(), b'S' as u32);
        assert_eq!(hotkey("Ctrl+1").virtual_key(), b'1' as u32);
        assert_eq!(hotkey("Ctrl+Alt+Delete").virtual_key(), 0x2E);
        assert_eq!(
            hotkey("Ctrl+Shift+Esc").key(),
            KeyCode::Named(NamedKey::Escape)
        );
        assert_eq!(hotkey("Ctrl+PgUp").virtual_key(), 0x21);
        assert_eq!(hotkey("Ctrl+PgDn").virtual_key(), 0x22);
        assert_eq!(hotkey("Ctrl+Up").virtual_key(), 0x26);
        assert_eq!(hotkey("Ctrl+Down").virtual_key(), 0x28);
        assert_eq!(hotkey("Ctrl+Left").virtual_key(), 0x25);
        assert_eq!(hotkey("Ctrl+Right").virtual_key(), 0x27);
        assert_eq!(hotkey("Ctrl+Enter").virtual_key(), 0x0D);
    }

    #[test]
    fn parse_rejects_malformed_specs_without_guessing() {
        assert_eq!(Hotkey::parse("   "), Err(HotkeyError::Empty));
        assert_eq!(
            Hotkey::parse("Space"),
            Err(HotkeyError::MissingModifier("Space".into()))
        );
        assert_eq!(
            Hotkey::parse("Ctrl+Shift"),
            Err(HotkeyError::MissingKey("Ctrl+Shift".into()))
        );
        assert_eq!(
            Hotkey::parse("Ctrl+"),
            Err(HotkeyError::InvalidSyntax("Ctrl+".into()))
        );
        assert_eq!(
            Hotkey::parse("Ctrl++A"),
            Err(HotkeyError::InvalidSyntax("Ctrl++A".into()))
        );
        assert_eq!(
            Hotkey::parse("Hyper+Space"),
            Err(HotkeyError::UnknownModifier {
                token: "Hyper".into(),
                spec: "Hyper+Space".into()
            })
        );
        assert_eq!(
            Hotkey::parse("Ctrl+Banana"),
            Err(HotkeyError::UnknownKey {
                token: "Banana".into(),
                spec: "Ctrl+Banana".into()
            })
        );
        assert_eq!(
            Hotkey::parse("Ctrl+Control+A"),
            Err(HotkeyError::DuplicateModifier {
                modifier: "control".into(),
                spec: "Ctrl+Control+A".into()
            })
        );
        assert!(Hotkey::parse("Ctrl+F25").is_err());
        assert!(Hotkey::parse("Ctrl+F0").is_err());
    }

    #[test]
    fn new_rejects_empty_modifiers() {
        assert_eq!(
            Hotkey::new(Modifiers::NONE, KeyCode::Char('K')),
            Err(HotkeyError::MissingModifier("K".into()))
        );
        assert!(Hotkey::new(Modifiers::WIN, KeyCode::Char('K')).is_ok());
    }

    #[test]
    fn registered_hotkey_unregisters_on_drop() {
        let registrar = FakeRegistrar::default();
        let shared = registrar.clone();
        {
            let guard = RegisteredHotkey::register(registrar, 7, hotkey("Ctrl+Shift+Space"))
                .expect("fake registration");
            assert!(guard.is_active());
            assert_eq!(guard.id(), 7);
            assert_eq!(guard.hotkey().to_string(), "Ctrl+Shift+Space");
            assert_eq!(shared.log(), vec!["register 7 Ctrl+Shift+Space"]);
        }
        assert_eq!(
            shared.log(),
            vec!["register 7 Ctrl+Shift+Space", "unregister 7"]
        );
    }

    #[test]
    fn explicit_unregister_is_idempotent_and_drop_does_not_repeat() {
        let registrar = FakeRegistrar::default();
        let shared = registrar.clone();
        let mut guard =
            RegisteredHotkey::register(registrar, 3, hotkey("Ctrl+Shift+Q")).expect("register");
        guard.unregister().expect("unregister");
        assert!(!guard.is_active());
        guard.unregister().expect("second unregister is a no-op");
        drop(guard);
        assert_eq!(
            shared.log(),
            vec!["register 3 Ctrl+Shift+Q", "unregister 3"]
        );
    }

    #[test]
    fn registration_failure_is_propagated_and_nothing_is_left_registered() {
        let conflict = HotkeyError::Conflict {
            hotkey: "Ctrl+Shift+Space".into(),
            code: 1409,
        };
        let registrar = FakeRegistrar::with_register_error(conflict.clone());
        let shared = registrar.clone();
        let error = RegisteredHotkey::register(registrar, 1, hotkey("Ctrl+Shift+Space"))
            .expect_err("duplicate registration must fail");
        assert_eq!(error, conflict);
        assert_eq!(shared.log(), vec!["register 1 Ctrl+Shift+Space"]);
    }

    #[test]
    fn invalid_id_is_rejected_before_touching_the_registrar() {
        for id in [0, -1, i32::MIN] {
            let registrar = FakeRegistrar::default();
            let shared = registrar.clone();
            let error = RegisteredHotkey::register(registrar, id, hotkey("Ctrl+K"))
                .expect_err("non-positive id");
            assert_eq!(error, HotkeyError::InvalidId);
            assert!(shared.log().is_empty());
        }
    }

    #[test]
    fn failed_unregister_keeps_the_guard_active_and_drop_retries() {
        let failure = HotkeyError::UnregisterFailed {
            hotkey: "id 9".into(),
            code: 5,
        };
        let registrar = FakeRegistrar::with_unregister_error(failure.clone());
        let shared = registrar.clone();
        {
            let mut guard =
                RegisteredHotkey::register(registrar, 9, hotkey("Alt+Space")).expect("register");
            assert_eq!(guard.unregister(), Err(failure));
            assert!(
                guard.is_active(),
                "a failed unregister must not pretend success"
            );
        }
        assert_eq!(
            shared.log(),
            vec!["register 9 Alt+Space", "unregister 9", "unregister 9"]
        );
    }

    #[test]
    fn successful_retry_after_unregister_failure_clears_active_state() {
        let failure = HotkeyError::UnregisterFailed {
            hotkey: "id 4".into(),
            code: 5,
        };
        let registrar = FakeRegistrar::with_unregister_error(failure);
        let shared = registrar.clone();
        let mut guard =
            RegisteredHotkey::register(registrar, 4, hotkey("Ctrl+Alt+K")).expect("register");
        assert!(guard.unregister().is_err());
        shared.clear_unregister_error();
        guard.unregister().expect("retry succeeds");
        assert!(!guard.is_active());
        drop(guard);
        assert_eq!(
            shared.log(),
            vec!["register 4 Ctrl+Alt+K", "unregister 4", "unregister 4"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn real_registration_is_explicitly_unsupported_off_windows() {
        let error = GlobalHotkey::register(1, hotkey("Ctrl+Shift+Space"))
            .expect_err("off-Windows must be unsupported");
        assert_eq!(error, HotkeyError::Unsupported);
    }

    #[test]
    fn real_registration_rejects_a_non_positive_id_without_touching_the_os() {
        let error = GlobalHotkey::register(0, hotkey("Ctrl+Shift+Space"))
            .expect_err("a non-positive id must be rejected");
        #[cfg(windows)]
        assert_eq!(error, HotkeyError::InvalidId);
        #[cfg(not(windows))]
        assert_eq!(error, HotkeyError::Unsupported);
    }
}
