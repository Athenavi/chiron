//! Windows 原生通知（WinRT `Windows.UI.Notifications` toast）与进程内通知辅助逻辑。
//!
//! [`NativeNotifier`] 通过 `ToastNotificationManager::CreateToastNotifierWithId` 投递 toast，
//! 不创建窗口、不需要消息循环，也不读取用户通知历史。它**不会伪造成功**：
//!
//! - Windows 通知被用户/组策略禁用时（`ToastNotifier::Setting` 不是 `Enabled`），返回
//!   [`PlatformError::NotificationsUnavailable`]；
//! - WinRT 调用失败时返回 [`PlatformError::WindowsRuntime`]；
//! - 非 Windows 平台返回 [`PlatformError::Unsupported`]。
//!
//! 未打包（unpackaged）的 Win32 应用若要显示 toast，调用方必须让 AUMID 被 Shell 识别：注册
//! `HKCU\Software\Classes\AppUserModelId\<AUMID>`（至少提供 `DisplayName`，通常还有
//! `IconUri`），或创建一个带 `System.AppUserModel.ID` 属性的开始菜单快捷方式；AUMID 必须与
//! 传给 [`NativeNotifier::new`] 的 `app_id` 一致，且通常还需在进程启动早期调用
//! [`set_process_app_user_model_id`]。AUMID 不能包含空白字符，最长 128 个字符。打包应用使用
//! 包身份，无需上述注册。本模块不创建快捷方式、不写注册表，也不注册 toast 激活的 COM
//! 激活器；点击通知只会由系统处理，不会回调到本进程（第一切片只负责投递）。
//!
//! 即使 `Show` 返回成功，Focus Assist/勿扰、通知设置或未注册的 AUMID 仍可能让 toast 不显示；
//! 因此结果类型叫 [`NotificationOutcome::Submitted`]（Windows 已接受请求），而不是“用户已
//! 看到”。
//!
//! [`NotificationDeduplicator`] 与 [`UnreadCounter`] 是纯逻辑、可离线测试的辅助类型，
//! 供上层实现通知去重与托盘未读计数；[`NativeNotifier`] 内部也使用去重器，并在
//! Windows 上把去重键的哈希写入 toast 的 `Tag`/`Group`，让 Action Center 中同一键的新通知
//! 替换旧通知。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::PlatformError;

/// 标题允许的最大 Unicode 标量值数量。
pub const MAX_TITLE_CHARS: usize = 64;
/// 正文允许的最大 Unicode 标量值数量。
pub const MAX_BODY_CHARS: usize = 512;
/// 去重键允许的最大 Unicode 标量值数量。
pub const MAX_DEDUPE_KEY_CHARS: usize = 256;
/// 默认去重窗口。
pub const DEFAULT_DEDUPE_WINDOW: Duration = Duration::from_secs(30);

const MAX_APP_ID_CHARS: usize = 128;
const MAX_DEDUPE_ENTRIES: usize = 256;

/// 一条待投递的系统通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    title: String,
    body: String,
    dedupe_key: Option<String>,
}

impl Notification {
    /// 创建通知；`title` 必须非空，`body` 可以为空。
    pub fn new(title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            dedupe_key: None,
        }
    }

    /// 设置去重键。相同键在去重窗口内只会真正投递一次；Windows 上还会用该键的哈希作为
    /// toast 的 `Tag`，替换 Action Center 中的旧通知。
    pub fn with_dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }

    /// 标题。
    pub fn title(&self) -> &str {
        &self.title
    }

    /// 正文。
    pub fn body(&self) -> &str {
        &self.body
    }

    /// 去重键。
    pub fn dedupe_key(&self) -> Option<&str> {
        self.dedupe_key.as_deref()
    }

    /// 校验文本长度与字符；标题不能为空或只含空白，正文只允许换行与制表符作为控制字符。
    ///
    /// # 错误
    ///
    /// 任一约束不满足时返回 [`PlatformError::InvalidNotification`]。
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.title.trim().is_empty() {
            return Err(invalid_notification("title must not be empty"));
        }
        if self.title.chars().count() > MAX_TITLE_CHARS {
            return Err(invalid_notification(format!(
                "title must be at most {MAX_TITLE_CHARS} characters"
            )));
        }
        if self.title.chars().any(char::is_control) {
            return Err(invalid_notification(
                "title must not contain control characters",
            ));
        }
        if self.body.chars().count() > MAX_BODY_CHARS {
            return Err(invalid_notification(format!(
                "body must be at most {MAX_BODY_CHARS} characters"
            )));
        }
        if self
            .body
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
        {
            return Err(invalid_notification(
                "body must not contain control characters other than newline or tab",
            ));
        }
        if let Some(key) = &self.dedupe_key {
            if key.is_empty() {
                return Err(invalid_notification("dedupe key must not be empty"));
            }
            if key.chars().count() > MAX_DEDUPE_KEY_CHARS {
                return Err(invalid_notification(format!(
                    "dedupe key must be at most {MAX_DEDUPE_KEY_CHARS} characters"
                )));
            }
            if key.chars().any(char::is_control) {
                return Err(invalid_notification(
                    "dedupe key must not contain control characters",
                ));
            }
        }
        Ok(())
    }
}

/// [`NativeNotifier::notify`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationOutcome {
    /// Windows 已接受投递请求（不代表一定已显示：Focus Assist、通知设置等仍可抑制）。
    Submitted,
    /// 命中进程内去重窗口，本次没有调用系统 API。
    Suppressed,
}

/// 基于去重键与时间窗口的通知去重器。
///
/// 纯内存逻辑，使用调用方传入的 [`Instant`]，便于确定性测试。条目超过容量时淘汰最旧的
/// 记录；超过窗口的条目在每次操作时惰性清理。
#[derive(Debug)]
pub struct NotificationDeduplicator {
    window: Duration,
    capacity: usize,
    seen: HashMap<String, Instant>,
}

impl NotificationDeduplicator {
    /// 以默认容量（256）创建去重器。
    pub fn new(window: Duration) -> Self {
        Self::with_capacity(window, MAX_DEDUPE_ENTRIES)
    }

    /// 以显式容量创建去重器；容量至少为 1。
    pub fn with_capacity(window: Duration, capacity: usize) -> Self {
        Self {
            window,
            capacity: capacity.max(1),
            seen: HashMap::new(),
        }
    }

    /// 去重窗口。
    pub fn window(&self) -> Duration {
        self.window
    }

    /// 最大记录数。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前记录数。
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// 是否没有任何记录。
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// 清空所有记录。
    pub fn clear(&mut self) {
        self.seen.clear();
    }

    /// 尝试占用 `key`：窗口内已占用则返回 `false`，否则记录 `now` 并返回 `true`。
    ///
    /// 窗口为 0 时永不去重。容量已满时会先淘汰最旧的记录。
    pub fn try_acquire(&mut self, key: &str, now: Instant) -> bool {
        self.prune(now);
        if self.seen.contains_key(key) {
            return false;
        }
        if self.seen.len() >= self.capacity
            && let Some(oldest) = self
                .seen
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(key, _)| key.clone())
        {
            self.seen.remove(&oldest);
        }
        self.seen.insert(key.to_string(), now);
        true
    }

    /// 移除某个键的记录（例如投递失败后回滚占用）。
    pub fn forget(&mut self, key: &str) {
        self.seen.remove(key);
    }

    fn prune(&mut self, now: Instant) {
        let window = self.window;
        self.seen
            .retain(|_, seen| now.saturating_duration_since(*seen) < window);
    }
}

/// 按会话/来源维护未读计数。
///
/// 纯内存逻辑；计数使用饱和加法，`total` 也是饱和加法。键为任意非空调用方约定的字符串
/// （本类型不校验键内容，便于与上层会话 ID 直接对应）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UnreadCounter {
    counts: HashMap<String, u32>,
}

impl UnreadCounter {
    /// 空计数器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 某个键的未读数加一，返回新值（饱和于 `u32::MAX`）。
    pub fn increment(&mut self, key: impl Into<String>) -> u32 {
        let key = key.into();
        let count = self.counts.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        *count
    }

    /// 设置某个键的未读数，返回旧值；设置为 0 会移除该键。
    pub fn set(&mut self, key: impl Into<String>, count: u32) -> u32 {
        let key = key.into();
        let previous = self.counts.get(&key).copied().unwrap_or(0);
        if count == 0 {
            self.counts.remove(&key);
        } else {
            self.counts.insert(key, count);
        }
        previous
    }

    /// 清除某个键的未读数，返回旧值。
    pub fn clear(&mut self, key: &str) -> u32 {
        self.counts.remove(key).unwrap_or(0)
    }

    /// 某个键的未读数。
    pub fn get(&self, key: &str) -> u32 {
        self.counts.get(key).copied().unwrap_or(0)
    }

    /// 所有键的未读总数（饱和加法）。
    pub fn total(&self) -> u32 {
        self.counts
            .values()
            .fold(0u32, |total, count| total.saturating_add(*count))
    }

    /// 是否没有任何未读。
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// 清空所有未读。
    pub fn clear_all(&mut self) {
        self.counts.clear();
    }
}

/// Windows 原生通知投递器。
///
/// 构造只校验 AUMID，不调用系统 API；每次 [`notify`](NativeNotifier::notify) 都会重新创建
/// `ToastNotifier`（WinRT 不要求常驻对象）。实例是 `Send + Sync` 的，可在后台线程调用。
pub struct NativeNotifier {
    app_id: String,
    dedupe_window: Duration,
    dedupe: Mutex<NotificationDeduplicator>,
}

impl NativeNotifier {
    /// 以应用 AUMID 创建投递器。
    ///
    /// # 错误
    ///
    /// AUMID 为空、超过 128 个字符或含控制字符时返回
    /// [`PlatformError::InvalidNotification`]。
    pub fn new(app_id: impl Into<String>) -> Result<Self, PlatformError> {
        let app_id = app_id.into();
        validate_app_id(&app_id)?;
        Ok(Self {
            app_id,
            dedupe_window: DEFAULT_DEDUPE_WINDOW,
            dedupe: Mutex::new(NotificationDeduplicator::new(DEFAULT_DEDUPE_WINDOW)),
        })
    }

    /// 设置进程内去重窗口（默认 30 秒）；窗口为 0 表示不去重。
    pub fn with_dedupe_window(mut self, window: Duration) -> Self {
        self.dedupe_window = window;
        self.dedupe = Mutex::new(NotificationDeduplicator::new(window));
        self
    }

    /// 当前 AUMID。
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// 当前去重窗口。
    pub fn dedupe_window(&self) -> Duration {
        self.dedupe_window
    }

    /// 投递一条通知。
    ///
    /// 带 `dedupe_key` 的通知若在窗口内已经投递过，直接返回
    /// [`NotificationOutcome::Suppressed`]，不调用 Windows API；投递失败会撤销本次去重占用，
    /// 使后续重试仍可投递。返回 [`NotificationOutcome::Submitted`] 只表示 Windows 已接受
    /// `Show` 请求；调用方需自行保证 AUMID 已注册，且仍可能被 Focus Assist/勿扰抑制。
    ///
    /// # 错误
    ///
    /// 通知内容非法时返回 [`PlatformError::InvalidNotification`]；Windows 通知被禁用时返回
    /// [`PlatformError::NotificationsUnavailable`]；WinRT 调用失败返回
    /// [`PlatformError::WindowsRuntime`]；非 Windows 返回 [`PlatformError::Unsupported`]。
    pub fn notify(
        &self,
        notification: &Notification,
    ) -> Result<NotificationOutcome, PlatformError> {
        notification.validate()?;
        let now = Instant::now();
        let mut dedupe = self
            .dedupe
            .lock()
            .map_err(|_| invalid_notification("notification dedupe state is poisoned"))?;
        let key = notification.dedupe_key();
        if let Some(key) = key
            && !dedupe.try_acquire(key, now)
        {
            return Ok(NotificationOutcome::Suppressed);
        }
        match self.deliver(notification) {
            Ok(()) => Ok(NotificationOutcome::Submitted),
            Err(error) => {
                if let Some(key) = key {
                    dedupe.forget(key);
                }
                Err(error)
            }
        }
    }

    /// 查询 Windows 当前是否允许本应用显示通知（不显示任何通知）。
    ///
    /// # 错误
    ///
    /// WinRT 调用失败时返回 [`PlatformError::WindowsRuntime`]；非 Windows 返回
    /// [`PlatformError::Unsupported`]。
    pub fn is_enabled(&self) -> Result<bool, PlatformError> {
        platform_is_enabled(&self.app_id)
    }

    #[cfg(windows)]
    fn deliver(&self, notification: &Notification) -> Result<(), PlatformError> {
        winrt::show(&self.app_id, notification)
    }

    #[cfg(not(windows))]
    fn deliver(&self, _notification: &Notification) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "system notifications (Windows only)",
        ))
    }
}

/// 设置当前进程的显式 AppUserModelID（进程级、只能成功设置一次，之后调用会失败）。
///
/// 应在创建任何窗口或投递通知之前调用。它只设置进程身份，**不会**注册 AUMID 的
/// `AppUserModelId` 注册项或开始菜单快捷方式；未打包应用仍需自行完成注册，toast 才能显示。
///
/// # 错误
///
/// AUMID 非法时返回 [`PlatformError::InvalidNotification`]；Win32 返回失败 HRESULT 时返回
/// [`PlatformError::WindowsRuntime`]；非 Windows 返回 [`PlatformError::Unsupported`]。
pub fn set_process_app_user_model_id(app_id: &str) -> Result<(), PlatformError> {
    validate_app_id(app_id)?;
    #[cfg(windows)]
    {
        let wide: Vec<u16> = app_id.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated and stays alive for the duration of the call.
        let hr = unsafe {
            windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(wide.as_ptr())
        };
        if hr < 0 {
            return Err(PlatformError::WindowsRuntime {
                operation: "SetCurrentProcessExplicitAppUserModelID",
                code: hr,
            });
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported(
            "AppUserModelID registration (Windows only)",
        ))
    }
}

#[cfg(windows)]
fn platform_is_enabled(app_id: &str) -> Result<bool, PlatformError> {
    winrt::is_enabled(app_id)
}

#[cfg(not(windows))]
fn platform_is_enabled(_app_id: &str) -> Result<bool, PlatformError> {
    Err(PlatformError::Unsupported(
        "system notifications (Windows only)",
    ))
}

fn invalid_notification(message: impl Into<String>) -> PlatformError {
    PlatformError::InvalidNotification(message.into())
}

fn validate_app_id(app_id: &str) -> Result<(), PlatformError> {
    if app_id.trim().is_empty() {
        return Err(invalid_notification("app id must not be empty"));
    }
    if app_id.chars().count() > MAX_APP_ID_CHARS {
        return Err(invalid_notification(format!(
            "app id must be at most {MAX_APP_ID_CHARS} characters"
        )));
    }
    if app_id.chars().any(char::is_whitespace) {
        return Err(invalid_notification("app id must not contain whitespace"));
    }
    if app_id.chars().any(char::is_control) {
        return Err(invalid_notification(
            "app id must not contain control characters",
        ));
    }
    Ok(())
}

/// 生成 toast 的 XML 内容（`ToastText02` 模板）。
///
/// 标题与正文会被 XML 转义；调用方应先通过 [`Notification::validate`]。
#[cfg(any(windows, test))]
pub(crate) fn toast_xml(notification: &Notification) -> String {
    format!(
        "<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{}</text><text id=\"2\">{}</text></binding></visual></toast>",
        xml_escape(notification.title()),
        xml_escape(notification.body())
    )
}

/// 把去重键映射为 16 个十六进制字符的稳定 `Tag`（FNV-1a 64 位）。
///
/// Windows toast 的 `Tag` 最长 16 个字符；进程内去重仍以完整键为准。
#[cfg(any(windows, test))]
pub(crate) fn toast_tag(key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(any(windows, test))]
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(windows)]
mod winrt {
    //! WinRT toast 绑定（`windows` crate 的安全包装）。

    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{
        NotificationSetting, ToastNotification, ToastNotificationManager, ToastNotifier,
    };
    use windows::core::{Error, HSTRING};

    use super::{Notification, toast_tag, toast_xml};
    use crate::PlatformError;

    const TOAST_GROUP: &str = "chiron";

    pub(super) fn is_enabled(app_id: &str) -> Result<bool, PlatformError> {
        let notifier = notifier(app_id)?;
        let setting = notifier
            .Setting()
            .map_err(|error| runtime_error("ToastNotifier::Setting", &error))?;
        Ok(setting == NotificationSetting::Enabled)
    }

    pub(super) fn show(app_id: &str, notification: &Notification) -> Result<(), PlatformError> {
        let notifier = notifier(app_id)?;
        let setting = notifier
            .Setting()
            .map_err(|error| runtime_error("ToastNotifier::Setting", &error))?;
        if setting != NotificationSetting::Enabled {
            return Err(PlatformError::NotificationsUnavailable(format!(
                "Windows notification setting is {setting:?}"
            )));
        }
        let document =
            XmlDocument::new().map_err(|error| runtime_error("XmlDocument::new", &error))?;
        document
            .LoadXml(&HSTRING::from(toast_xml(notification)))
            .map_err(|error| runtime_error("XmlDocument::LoadXml", &error))?;
        let toast = ToastNotification::CreateToastNotification(&document)
            .map_err(|error| runtime_error("ToastNotification::CreateToastNotification", &error))?;
        if let Some(key) = notification.dedupe_key() {
            toast
                .SetTag(&HSTRING::from(toast_tag(key)))
                .map_err(|error| runtime_error("ToastNotification::SetTag", &error))?;
            toast
                .SetGroup(&HSTRING::from(TOAST_GROUP))
                .map_err(|error| runtime_error("ToastNotification::SetGroup", &error))?;
        }
        notifier
            .Show(&toast)
            .map_err(|error| runtime_error("ToastNotifier::Show", &error))?;
        Ok(())
    }

    fn notifier(app_id: &str) -> Result<ToastNotifier, PlatformError> {
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id)).map_err(
            |error| {
                runtime_error(
                    "ToastNotificationManager::CreateToastNotifierWithId",
                    &error,
                )
            },
        )
    }

    fn runtime_error(operation: &'static str, error: &Error) -> PlatformError {
        PlatformError::WindowsRuntime {
            operation,
            code: error.code().0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_notification_passes_validation() {
        Notification::new("Build finished", "The task completed in 12s.")
            .with_dedupe_key("task-42:done")
            .validate()
            .unwrap();
        Notification::new("Title only", "").validate().unwrap();
        Notification::new("Multiline", "line one\nline two\tindented")
            .validate()
            .unwrap();
    }

    #[test]
    fn rejects_invalid_notification_text() {
        for (title, body) in [
            ("", "body"),
            ("   ", "body"),
            ("bad\ntitle", "body"),
            ("nul\0title", "body"),
            ("title", "carriage\rreturn"),
            ("title", "bell\u{7}"),
        ] {
            assert!(
                matches!(
                    Notification::new(title, body).validate(),
                    Err(PlatformError::InvalidNotification(_))
                ),
                "notification should be rejected: {title:?} / {body:?}"
            );
        }
        let long_title = "a".repeat(MAX_TITLE_CHARS + 1);
        assert!(Notification::new(long_title, "body").validate().is_err());
        let long_body = "a".repeat(MAX_BODY_CHARS + 1);
        assert!(Notification::new("title", long_body).validate().is_err());
    }

    #[test]
    fn rejects_invalid_dedupe_keys() {
        for key in ["", "bad\nkey", "nul\0key"] {
            assert!(
                matches!(
                    Notification::new("title", "body")
                        .with_dedupe_key(key)
                        .validate(),
                    Err(PlatformError::InvalidNotification(_))
                ),
                "dedupe key should be rejected: {key:?}"
            );
        }
        let long_key = "a".repeat(MAX_DEDUPE_KEY_CHARS + 1);
        assert!(
            Notification::new("title", "body")
                .with_dedupe_key(long_key)
                .validate()
                .is_err()
        );
    }

    #[cfg(any(windows, test))]
    #[test]
    fn toast_xml_uses_text_template_and_escapes_content() {
        let notification = Notification::new("A < B & \"C\"", "line1\n<tag>'x'");
        let xml = toast_xml(&notification);
        assert!(xml.starts_with("<toast><visual><binding template=\"ToastText02\">"));
        assert!(xml.contains("<text id=\"1\">A &lt; B &amp; &quot;C&quot;</text>"));
        assert!(xml.contains("<text id=\"2\">line1\n&lt;tag&gt;&apos;x&apos;</text>"));
        assert!(!xml.contains("<tag>"));
    }

    #[cfg(any(windows, test))]
    #[test]
    fn toast_tag_is_stable_sixteen_hex_chars() {
        let tag = toast_tag("conversation-42:message-7");
        assert_eq!(tag.len(), 16);
        assert!(tag.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(tag, toast_tag("conversation-42:message-7"));
        assert_ne!(tag, toast_tag("conversation-42:message-8"));
    }

    #[test]
    fn dedupe_suppresses_within_window_and_allows_after() {
        let start = Instant::now();
        let mut dedupe = NotificationDeduplicator::new(Duration::from_secs(30));

        assert!(dedupe.try_acquire("a", start));
        assert!(!dedupe.try_acquire("a", start + Duration::from_secs(29)));
        assert!(dedupe.try_acquire("b", start + Duration::from_secs(29)));
        assert!(dedupe.try_acquire("a", start + Duration::from_secs(30)));
        assert_eq!(dedupe.len(), 2);
        assert!(!dedupe.is_empty());
    }

    #[test]
    fn dedupe_prunes_old_entries_and_honours_capacity() {
        let start = Instant::now();
        let mut dedupe = NotificationDeduplicator::with_capacity(Duration::from_secs(10), 2);

        assert!(dedupe.try_acquire("a", start));
        assert!(dedupe.try_acquire("b", start + Duration::from_secs(1)));
        assert!(dedupe.try_acquire("c", start + Duration::from_secs(2)));
        assert_eq!(dedupe.len(), 2);
        // 最旧的 "a" 已被淘汰，可以立即再次占用。
        assert!(dedupe.try_acquire("a", start + Duration::from_secs(3)));

        // 超过窗口后所有条目都被清理。
        assert!(dedupe.try_acquire("d", start + Duration::from_secs(20)));
        assert_eq!(dedupe.len(), 1);
    }

    #[test]
    fn dedupe_forget_and_zero_window_behave_as_documented() {
        let start = Instant::now();
        let mut dedupe = NotificationDeduplicator::new(Duration::from_secs(5));
        assert!(dedupe.try_acquire("a", start));
        assert!(!dedupe.try_acquire("a", start));
        dedupe.forget("a");
        assert!(dedupe.try_acquire("a", start));
        dedupe.clear();
        assert!(dedupe.is_empty());

        let mut no_dedupe = NotificationDeduplicator::new(Duration::ZERO);
        assert!(no_dedupe.try_acquire("a", start));
        assert!(no_dedupe.try_acquire("a", start));
    }

    #[test]
    fn unread_counter_tracks_per_key_and_saturates() {
        let mut counter = UnreadCounter::new();
        assert!(counter.is_empty());
        assert_eq!(counter.increment("conversation-a"), 1);
        assert_eq!(counter.increment("conversation-a"), 2);
        assert_eq!(counter.increment("conversation-b"), 1);
        assert_eq!(counter.get("conversation-a"), 2);
        assert_eq!(counter.total(), 3);

        assert_eq!(counter.set("conversation-a", 5), 2);
        assert_eq!(counter.total(), 6);
        assert_eq!(counter.clear("conversation-b"), 1);
        assert_eq!(counter.get("conversation-b"), 0);

        counter.set("conversation-a", u32::MAX);
        counter.set("conversation-b", 10);
        assert_eq!(counter.total(), u32::MAX);
        assert_eq!(counter.increment("conversation-b"), 11);
        assert_eq!(counter.set("conversation-b", 0), 11);
        assert_eq!(counter.get("conversation-b"), 0);

        counter.clear_all();
        assert!(counter.is_empty());
        assert_eq!(counter.total(), 0);
    }

    #[test]
    fn notifier_validates_app_id_without_touching_the_os() {
        for app_id in ["", "   ", "bad app", "bad\napp", "nul\0app"] {
            assert!(
                matches!(
                    NativeNotifier::new(app_id),
                    Err(PlatformError::InvalidNotification(_))
                ),
                "app id should be rejected: {app_id:?}"
            );
        }
        let too_long = "a".repeat(MAX_APP_ID_CHARS + 1);
        assert!(NativeNotifier::new(too_long).is_err());

        let notifier = NativeNotifier::new("Chiron.Desktop").unwrap();
        assert_eq!(notifier.app_id(), "Chiron.Desktop");
        assert_eq!(notifier.dedupe_window(), DEFAULT_DEDUPE_WINDOW);
        let notifier = notifier.with_dedupe_window(Duration::from_secs(5));
        assert_eq!(notifier.dedupe_window(), Duration::from_secs(5));
    }

    #[test]
    fn notifier_rejects_invalid_notifications_before_delivery() {
        let notifier = NativeNotifier::new("Chiron.Desktop").unwrap();
        let err = notifier
            .notify(&Notification::new("", "body"))
            .expect_err("empty title must be rejected");
        assert!(matches!(err, PlatformError::InvalidNotification(_)));
    }

    #[cfg(not(windows))]
    #[test]
    fn notifier_reports_unsupported_off_windows() {
        let notifier = NativeNotifier::new("Chiron.Desktop").unwrap();
        let err = notifier
            .notify(&Notification::new("Title", "Body").with_dedupe_key("key"))
            .expect_err("off-windows delivery must be unsupported");
        assert!(matches!(err, PlatformError::Unsupported(_)));
        // 失败的投递不得留下去重占用。
        let err = notifier
            .notify(&Notification::new("Title", "Body").with_dedupe_key("key"))
            .expect_err("off-windows delivery must still be unsupported");
        assert!(matches!(err, PlatformError::Unsupported(_)));
        assert!(matches!(
            notifier.is_enabled(),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            set_process_app_user_model_id("Chiron.Desktop"),
            Err(PlatformError::Unsupported(_))
        ));
    }

    #[test]
    fn app_user_model_id_rejects_invalid_values_before_any_os_call() {
        for app_id in ["", "  ", "bad\napp"] {
            assert!(matches!(
                set_process_app_user_model_id(app_id),
                Err(PlatformError::InvalidNotification(_))
            ));
        }
    }

    /// Manual real-Windows smoke test (ignored by default):
    /// `cargo test -p chiron-platform windows_toast_smoke_attempt -- --ignored --nocapture`
    ///
    /// It registers the HKCU `AppUserModelId` entry (idempotent `reg.exe add`), sets the
    /// process AUMID, then asks the real `NativeNotifier` to show one toast. `Submitted`
    /// only means Windows accepted the request; Focus Assist or the session state can still
    /// suppress display, so the test prints the outcome instead of asserting it.
    #[cfg(windows)]
    #[test]
    #[ignore = "manual smoke test: writes HKCU AppUserModelId and tries to show a real Windows toast"]
    fn windows_toast_smoke_attempt() {
        const APP_ID: &str = "Chiron.Desktop";
        let key = format!("HKCU\\Software\\Classes\\AppUserModelId\\{APP_ID}");
        for (name, value) in [
            ("DisplayName", "Chiron".to_owned()),
            (
                "IconUri",
                std::env::current_exe()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
        ] {
            match std::process::Command::new("reg.exe")
                .args(["add", &key, "/v", name, "/t", "REG_SZ", "/d", &value, "/f"])
                .status()
            {
                Ok(status) => println!("reg.exe add {name} exited with {status}"),
                Err(error) => println!("failed to run reg.exe add {name}: {error}"),
            }
        }
        match set_process_app_user_model_id(APP_ID) {
            Ok(()) => println!("SetCurrentProcessExplicitAppUserModelID ok"),
            Err(error) => println!("set_process_app_user_model_id failed: {error}"),
        }
        let notifier = NativeNotifier::new(APP_ID).expect("constant AUMID is valid");
        println!(
            "ToastNotifier::Setting enabled: {:?}",
            notifier.is_enabled()
        );
        let notification = Notification::new(
            "Chiron 通知冒烟测试",
            "这是一条本机投递测试；看到它不代表后台轮询或托盘已验证。",
        )
        .with_dedupe_key("chiron-desktop-notify-smoke");
        println!("notify outcome: {:?}", notifier.notify(&notification));
    }
}
