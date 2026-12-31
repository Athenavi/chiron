//! 当前登录用户系统通知的轮询状态机、原生 toast 投递与 AUMID 注册。
//!
//! 本模块把“从网关拉取通知”和“把新通知交给 Windows”拆成两个可注入的接口
//! （[`NotificationSource`]、[`DeliverySink`]），[`NotificationPoller`] 只负责语义：
//!
//! - 首次拿到某个用户的快照只建立基线（记录已见 id、同步真实未读数），不重放历史；
//! - 之后只有“未见过的 id 且未读”才会尝试投递 toast，新 id 立即记为已见，重复轮询不会
//!   重复投递；
//! - 未读数始终取网关返回的完整 `unread`（不是本页条数），并饱和到 `u32`；
//! - 登出（本地无 token、或来源明确返回未认证）清空去重集、基线、用户与未读数；
//! - 切换用户（同一 token 换人）重置去重集并把新用户的首个快照当作基线；
//! - 拉取失败保留上次状态并限制日志频率；原生投递失败进入冷却期，冷却期内新通知只
//!   记入去重集、不再逐条调用系统 API，绝不把失败报告成成功。
//!
//! 真正的线程/运行时循环在 `notification_service` 中；本模块不创建线程，便于测试与在
//! 冒烟示例里复用 AUMID 注册逻辑。

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chiron_client::{ChironClient, ClientError, NotificationItem};
use chiron_platform::notify::Notification;
use tracing::{info, warn};

/// 进程与 `HKCU\Software\Classes\AppUserModelId\<AUMID>` 共用的应用标识。
pub const APP_USER_MODEL_ID: &str = "Chiron.Desktop";
/// 已登录时的轮询间隔。
pub const NOTIFICATION_POLL_INTERVAL: Duration = Duration::from_secs(20);
/// 未登录时只做本地 `is_authenticated` 检查的间隔；此路径不发起网络请求。
pub const SIGNED_OUT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 每次拉取的通知条数（网关上限 100）；未读数始终来自响应里的完整计数。
pub const NOTIFICATION_PAGE_LIMIT: u32 = 50;
/// 记住的已见通知 id 上限；超出后淘汰最旧的记录。
pub const MAX_SEEN_IDS: usize = 512;
/// 原生通知投递失败后的冷却时间：冷却期内不逐条重试，避免失败风暴。
pub const DELIVERY_BACKOFF: Duration = Duration::from_secs(300);
/// 同类失败日志的最小间隔。
pub const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);

const MAX_TITLE_CHARS: usize = 64;
const MAX_BODY_CHARS: usize = 512;
const MAX_DEDUPE_KEY_CHARS: usize = 256;
const DEDUPE_KEY_PREFIX: &str = "chiron-notification:";

/// 一次拉取的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    /// 本地没有 token，或来源明确判定为未认证。
    SignedOut,
    /// 网络/服务端失败：保留上次状态，下个周期再试。
    Failed(String),
    /// 当前登录用户的通知快照。
    Snapshot {
        /// 当前登录用户 id；用于发现“未登出直接换人”。
        user_id: String,
        /// 该用户的完整未读数。
        unread: u64,
        /// 最新一页通知（新的在前）。
        items: Vec<NotificationItem>,
    },
}

/// 可注入的通知来源。
pub trait NotificationSource: Send {
    /// 本地是否持有登录 token（不发起网络请求）。
    fn is_authenticated(&self) -> bool;
    /// 拉取当前用户与通知快照。
    fn fetch(&mut self) -> FetchOutcome;
}

/// 可注入的原生投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryResult {
    /// Windows 已接受 `Show` 请求（不代表用户看到了通知）。
    Submitted,
    /// 投递器自身的去重窗口抑制了本次调用。
    Suppressed,
    /// 投递失败（Windows 通知被禁用、WinRT 失败或其他平台不支持）。
    Failed(String),
}

/// 可注入的原生通知投递器。
pub trait DeliverySink {
    /// 投递一条已经构造好的通知。
    fn deliver(&mut self, notification: &Notification) -> DeliveryResult;
}

/// 轮询状态机对外报告的事件（由调用方负责写日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollEvent {
    /// 已登出；去重集、基线与未读数已清空。
    SignedOut { cleared_unread: u32 },
    /// 检测到登录用户变化；去重集已重置，新用户首个快照按基线处理。
    SwitchedUser,
    /// 记录了基线（不投递历史通知）。
    Baseline { count: usize },
    /// 未读数发生变化。
    UnreadChanged { from: u32, to: u32 },
    /// 成功把若干新通知提交给 Windows。
    Delivered { count: usize },
    /// 原生投递失败；进入冷却期。
    DeliveryFailed { detail: String },
    /// 因投递冷却期跳过了若干新通知的 toast（它们已被记为已见，未读数仍会更新）。
    DeliverySkipped { count: usize },
    /// 拉取失败；状态保持不变。
    SourceFailed { detail: String },
}

/// 一次 [`NotificationPoller::poll_once`] 的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PollReport {
    /// 轮询后的未读数（0 表示未登录/无未读）。
    pub unread: u32,
    /// 与轮询前相比未读数是否变化（调用方据此更新托盘）。
    pub unread_changed: bool,
    /// 本次发生的事件。
    pub events: Vec<PollEvent>,
}

/// 通知轮询状态机。
#[derive(Debug)]
pub struct NotificationPoller {
    user_id: Option<String>,
    baseline_done: bool,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    unread: u32,
    delivery_retry_after: Option<Instant>,
    last_source_error_log: Option<Instant>,
    last_delivery_error_log: Option<Instant>,
}

impl Default for NotificationPoller {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationPoller {
    /// 空状态：未登录、没有基线、未读数为 0。
    pub fn new() -> Self {
        Self {
            user_id: None,
            baseline_done: false,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            unread: 0,
            delivery_retry_after: None,
            last_source_error_log: None,
            last_delivery_error_log: None,
        }
    }

    /// 当前未读数。
    #[cfg(test)]
    pub fn unread(&self) -> u32 {
        self.unread
    }

    /// 当前跟踪的用户 id。
    #[cfg(test)]
    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }

    /// 是否已经为当前用户建立过基线。
    #[cfg(test)]
    pub fn is_baseline_done(&self) -> bool {
        self.baseline_done
    }

    /// 当前已见通知 id 的数量。
    #[cfg(test)]
    pub fn seen_count(&self) -> usize {
        self.seen.len()
    }

    /// 执行一个轮询周期。
    pub fn poll_once(
        &mut self,
        source: &mut dyn NotificationSource,
        sink: &mut dyn DeliverySink,
        now: Instant,
    ) -> PollReport {
        let mut report = PollReport {
            unread: self.unread,
            ..PollReport::default()
        };
        if !source.is_authenticated() {
            self.finish_signed_out(&mut report);
            return report;
        }
        match source.fetch() {
            FetchOutcome::SignedOut => self.finish_signed_out(&mut report),
            FetchOutcome::Failed(detail) => {
                if Self::should_log(&mut self.last_source_error_log, now) {
                    report.events.push(PollEvent::SourceFailed { detail });
                }
            }
            FetchOutcome::Snapshot {
                user_id,
                unread,
                items,
            } => {
                self.last_source_error_log = None;
                if self.user_id.as_deref() != Some(user_id.as_str()) {
                    let switched = self.user_id.is_some();
                    self.clear_dedupe();
                    self.baseline_done = false;
                    self.user_id = Some(user_id);
                    if switched {
                        report.events.push(PollEvent::SwitchedUser);
                    }
                }
                let baseline = !self.baseline_done;
                let mut fresh = Vec::new();
                for item in &items {
                    if item.id.is_empty() || !self.mark_seen(&item.id) {
                        continue;
                    }
                    if !baseline && item.is_unread() {
                        fresh.push(item.clone());
                    }
                }
                if baseline {
                    self.baseline_done = true;
                    report.events.push(PollEvent::Baseline {
                        count: self.seen.len(),
                    });
                }
                let new_unread = u32::try_from(unread).unwrap_or(u32::MAX);
                if new_unread != self.unread {
                    report.events.push(PollEvent::UnreadChanged {
                        from: self.unread,
                        to: new_unread,
                    });
                    self.unread = new_unread;
                    report.unread_changed = true;
                }
                // 快照是新的在前；按时间顺序（旧的在前）投递，最新的一条最后出现。
                fresh.reverse();
                self.deliver(fresh, sink, now, &mut report);
            }
        }
        report.unread = self.unread;
        report
    }

    fn finish_signed_out(&mut self, report: &mut PollReport) {
        let previous_unread = self.unread;
        let had_user = self.user_id.take().is_some();
        self.clear_dedupe();
        self.baseline_done = false;
        self.unread = 0;
        self.delivery_retry_after = None;
        self.last_source_error_log = None;
        self.last_delivery_error_log = None;
        if had_user || previous_unread != 0 {
            report.events.push(PollEvent::SignedOut {
                cleared_unread: previous_unread,
            });
        }
        report.unread = 0;
        report.unread_changed = previous_unread != 0;
    }

    fn clear_dedupe(&mut self) {
        self.seen.clear();
        self.seen_order.clear();
    }

    /// 记录一个 id；返回 `true` 表示此前未见过。
    fn mark_seen(&mut self, id: &str) -> bool {
        if !self.seen.insert(id.to_owned()) {
            return false;
        }
        self.seen_order.push_back(id.to_owned());
        while self.seen_order.len() > MAX_SEEN_IDS {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }

    fn deliver(
        &mut self,
        fresh: Vec<NotificationItem>,
        sink: &mut dyn DeliverySink,
        now: Instant,
        report: &mut PollReport,
    ) {
        if fresh.is_empty() {
            return;
        }
        if self
            .delivery_retry_after
            .is_some_and(|retry_after| now < retry_after)
        {
            report
                .events
                .push(PollEvent::DeliverySkipped { count: fresh.len() });
            return;
        }
        let total = fresh.len();
        let mut submitted = 0usize;
        for (index, item) in fresh.iter().enumerate() {
            let notification = notification_for_item(item);
            match sink.deliver(&notification) {
                DeliveryResult::Submitted => {
                    submitted += 1;
                    self.delivery_retry_after = None;
                    self.last_delivery_error_log = None;
                }
                DeliveryResult::Suppressed => {}
                DeliveryResult::Failed(detail) => {
                    self.delivery_retry_after = Some(now + DELIVERY_BACKOFF);
                    if Self::should_log(&mut self.last_delivery_error_log, now) {
                        report.events.push(PollEvent::DeliveryFailed { detail });
                    }
                    let remaining = total - index - 1;
                    if remaining > 0 {
                        report
                            .events
                            .push(PollEvent::DeliverySkipped { count: remaining });
                    }
                    break;
                }
            }
        }
        if submitted > 0 {
            report
                .events
                .push(PollEvent::Delivered { count: submitted });
        }
    }

    fn should_log(last: &mut Option<Instant>, now: Instant) -> bool {
        match *last {
            Some(at) if now.saturating_duration_since(at) < ERROR_LOG_INTERVAL => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }
}

/// 把一条 `NotificationItem` 变成可投递的 [`Notification`]。
///
/// 标题按 kind 使用固定文案（未知 kind 用通用文案）；正文优先使用 `detail`，并把除换行/
/// 制表符外的控制字符替换为空格；标题最多 64 个 Unicode 标量值、正文最多 512 个、去重键最多
/// 256 个字符，与 `Notification::validate` 的上限一致。
pub fn notification_for_item(item: &NotificationItem) -> Notification {
    let title = match item.kind.as_str() {
        chiron_client::NOTIFICATION_KIND_TURN_FAILED => "Chiron · 回合失败",
        chiron_client::NOTIFICATION_KIND_TURN_INTERRUPTED => "Chiron · 回合被中断",
        _ => "Chiron · 系统通知",
    };
    let default_detail = match item.kind.as_str() {
        chiron_client::NOTIFICATION_KIND_TURN_FAILED => "回合执行失败，详情见 Chiron 的通知列表。",
        chiron_client::NOTIFICATION_KIND_TURN_INTERRUPTED => {
            "回合因应用中断而失败，详情见 Chiron 的通知列表。"
        }
        _ => "收到一条新的系统通知，详情见 Chiron 的通知列表。",
    };
    let mut body = String::new();
    if let Some(detail) = item.detail.as_deref() {
        let detail = sanitize_text(detail).trim().to_owned();
        if !detail.is_empty() {
            body.push_str(&detail);
            body.push('\n');
        }
    }
    if body.is_empty() {
        body.push_str(default_detail);
        body.push('\n');
    }
    body.push_str("会话 ");
    body.push_str(&sanitize_text(&item.session_id));
    let body = truncate_chars(&body, MAX_BODY_CHARS);
    Notification::new(truncate_chars(title, MAX_TITLE_CHARS), body)
        .with_dedupe_key(dedupe_key_for(&item.id))
}

fn dedupe_key_for(id: &str) -> String {
    let budget = MAX_DEDUPE_KEY_CHARS - DEDUPE_KEY_PREFIX.chars().count();
    let mut key = String::from(DEDUPE_KEY_PREFIX);
    key.extend(sanitize_text(id).chars().take(budget));
    key
}

/// 去掉 `Notification::validate` 不接受的控制字符（保留换行与制表符）。
fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 生产环境通知来源：真实调用 `ChironClient::current_session` 与
/// `ChironClient::list_notifications`。
///
/// 它持有自己的单线程 Tokio runtime，只在后台通知线程里被 `block_on`；未登录时只调用本地
/// `is_authenticated`，不会发出任何请求。
pub struct ClientNotificationSource {
    client: Arc<dyn ChironClient>,
    runtime: tokio::runtime::Runtime,
}

impl ClientNotificationSource {
    /// 创建来源及其私有 runtime。
    pub fn new(client: Arc<dyn ChironClient>) -> Result<Self, std::io::Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("chiron-notify-net")
            .build()?;
        Ok(Self { client, runtime })
    }
}

impl NotificationSource for ClientNotificationSource {
    fn is_authenticated(&self) -> bool {
        self.client.is_authenticated()
    }

    fn fetch(&mut self) -> FetchOutcome {
        if !self.client.is_authenticated() {
            return FetchOutcome::SignedOut;
        }
        let user = match self.runtime.block_on(self.client.current_session()) {
            Ok(user) => user,
            Err(ClientError::Unauthenticated(_)) => return FetchOutcome::SignedOut,
            Err(error) => {
                return FetchOutcome::Failed(format!("reading the signed-in user failed: {error}"));
            }
        };
        match self.runtime.block_on(self.client.list_notifications(
            NOTIFICATION_PAGE_LIMIT,
            0,
            false,
        )) {
            Ok(page) => FetchOutcome::Snapshot {
                user_id: user.id,
                unread: page.unread,
                items: page.items,
            },
            Err(ClientError::Unauthenticated(_)) => FetchOutcome::SignedOut,
            Err(error) => FetchOutcome::Failed(format!("listing notifications failed: {error}")),
        }
    }
}

/// 在进程启动早期设置 AUMID，并为当前用户幂等注册 `AppUserModelId` 键。
///
/// 失败不会阻止启动，只记录日志。
pub fn configure_native_notifications() {
    match install_app_user_model_id() {
        Ok(()) => info!(
            app_id = APP_USER_MODEL_ID,
            "process AUMID set and HKCU AppUserModelId registration ensured"
        ),
        Err(error) => warn!(
            %error,
            app_id = APP_USER_MODEL_ID,
            "failed to set/register the process AUMID; native notifications may not be displayed (startup continues)"
        ),
    }
}

/// 设置进程显式 AUMID，并写入当前用户的
/// `HKCU\Software\Classes\AppUserModelId\<AUMID>`（`DisplayName` 与 `IconUri`）。
///
/// 注册是幂等的（已存在则覆盖同名值）；不写 HKLM，也不创建快捷方式。返回的错误只描述
/// 失败原因，由调用方决定记录日志还是忽略。
pub fn install_app_user_model_id() -> Result<(), String> {
    #[cfg(windows)]
    {
        chiron_platform::notify::set_process_app_user_model_id(APP_USER_MODEL_ID)
            .map_err(|error| format!("setting the process AUMID failed: {error}"))?;
        windows_identity::register_app_user_model_id(APP_USER_MODEL_ID, "Chiron").map_err(
            |error| format!("registering the HKCU AppUserModelId entry failed: {error}"),
        )?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("native Windows notifications are only supported on Windows".to_owned())
    }
}

#[cfg(windows)]
mod windows_identity {
    use chiron_platform::PlatformError;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
        REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };

    pub(super) fn register_app_user_model_id(
        app_id: &str,
        display_name: &str,
    ) -> Result<(), PlatformError> {
        // 先解析图标路径，避免创建注册表键之后再遇到 I/O 错误而没有关闭句柄。
        let icon_uri = std::env::current_exe()
            .map_err(PlatformError::Io)?
            .to_string_lossy()
            .into_owned();
        let subkey = wide(&format!("Software\\Classes\\AppUserModelId\\{app_id}"));
        let mut key: HKEY = std::ptr::null_mut();
        let mut disposition: u32 = 0;
        // SAFETY: `subkey` is NUL-terminated and alive for the call; the remaining optional
        // pointers are null as documented, and `key` is a valid out-parameter.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                std::ptr::null(),
                &mut key,
                &mut disposition,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(PlatformError::Os {
                operation: "RegCreateKeyExW(AppUserModelId)",
                code: status,
            });
        }
        let display = wide(display_name);
        let icon = wide(&icon_uri);
        let result =
            set_value(key, "DisplayName", &display).and_then(|()| set_value(key, "IconUri", &icon));
        // SAFETY: `key` was returned by a successful RegCreateKeyExW above and is closed once.
        unsafe {
            RegCloseKey(key);
        }
        result
    }

    fn set_value(key: HKEY, name: &str, value: &[u16]) -> Result<(), PlatformError> {
        let name = wide(name);
        let bytes = std::mem::size_of_val(value);
        // SAFETY: `name` is NUL-terminated and alive for the call; `value` is a NUL-terminated
        // UTF-16 buffer of `bytes` bytes owned by the caller.
        let status = unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast::<u8>(),
                bytes as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(PlatformError::Os {
                operation: "RegSetValueExW(AppUserModelId)",
                code: status,
            });
        }
        Ok(())
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeSource {
        authenticated: bool,
        outcomes: VecDeque<FetchOutcome>,
    }

    impl FakeSource {
        fn new(outcomes: impl IntoIterator<Item = FetchOutcome>) -> Self {
            Self {
                authenticated: true,
                outcomes: outcomes.into_iter().collect(),
            }
        }

        fn signed_out() -> Self {
            Self {
                authenticated: false,
                outcomes: VecDeque::new(),
            }
        }
    }

    impl NotificationSource for FakeSource {
        fn is_authenticated(&self) -> bool {
            self.authenticated
        }

        fn fetch(&mut self) -> FetchOutcome {
            self.outcomes
                .pop_front()
                .unwrap_or(FetchOutcome::Failed("no scripted outcome".to_owned()))
        }
    }

    struct FakeSink {
        results: VecDeque<DeliveryResult>,
        calls: usize,
        delivered: Vec<Notification>,
    }

    impl FakeSink {
        fn ok() -> Self {
            Self {
                results: VecDeque::new(),
                calls: 0,
                delivered: Vec::new(),
            }
        }

        fn failing(message: &str) -> Self {
            let mut sink = Self::ok();
            for _ in 0..8 {
                sink.results
                    .push_back(DeliveryResult::Failed(message.to_owned()));
            }
            sink
        }
    }

    impl DeliverySink for FakeSink {
        fn deliver(&mut self, notification: &Notification) -> DeliveryResult {
            self.calls += 1;
            self.delivered.push(notification.clone());
            self.results
                .pop_front()
                .unwrap_or(DeliveryResult::Submitted)
        }
    }

    fn item(id: &str, unread: bool) -> NotificationItem {
        NotificationItem {
            id: id.to_owned(),
            kind: chiron_client::NOTIFICATION_KIND_TURN_FAILED.to_owned(),
            session_id: "session-1".to_owned(),
            turn_id: "turn-1".to_owned(),
            detail: Some("provider returned an error".to_owned()),
            read_at: (!unread).then_some(1_700_000_000_000),
            created_at: 1_700_000_000_000,
        }
    }

    fn snapshot(user: &str, unread: u64, items: Vec<NotificationItem>) -> FetchOutcome {
        FetchOutcome::Snapshot {
            user_id: user.to_owned(),
            unread,
            items,
        }
    }

    #[test]
    fn baseline_records_history_without_toasts_and_syncs_unread() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([snapshot(
            "user-a",
            2,
            vec![item("n1", true), item("n2", true)],
        )]);
        let mut sink = FakeSink::ok();

        let report = poller.poll_once(&mut source, &mut sink, now);

        assert_eq!(sink.calls, 0, "baseline history must not be toasted");
        assert_eq!(report.unread, 2);
        assert!(report.unread_changed);
        assert!(report.events.contains(&PollEvent::Baseline { count: 2 }));
        assert!(poller.is_baseline_done());
        assert_eq!(poller.seen_count(), 2);

        // 同一快照再次轮询：无事件、无投递、未读数不变。
        source.outcomes.push_back(snapshot(
            "user-a",
            2,
            vec![item("n1", true), item("n2", true)],
        ));
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 0);
        assert!(report.events.is_empty());
        assert!(!report.unread_changed);
    }

    #[test]
    fn new_ids_are_delivered_once_and_unread_follows_the_server() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 1, vec![item("n1", true)]),
            snapshot(
                "user-a",
                3,
                vec![item("n3", true), item("n2", true), item("n1", true)],
            ),
            snapshot(
                "user-a",
                3,
                vec![item("n3", true), item("n2", true), item("n1", true)],
            ),
        ]);
        let mut sink = FakeSink::ok();

        poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 0);

        let report = poller.poll_once(&mut source, &mut sink, now);
        // 新的在前 -> 按时间顺序投递 n2 再 n3，每条只投递一次。
        let ids: Vec<_> = sink
            .delivered
            .iter()
            .map(|notification| notification.dedupe_key().unwrap().to_owned())
            .collect();
        assert_eq!(
            ids,
            vec![
                "chiron-notification:n2".to_owned(),
                "chiron-notification:n3".to_owned()
            ]
        );
        assert_eq!(report.unread, 3);
        assert!(report.unread_changed);
        assert!(report.events.contains(&PollEvent::Delivered { count: 2 }));
        assert!(
            report
                .events
                .contains(&PollEvent::UnreadChanged { from: 1, to: 3 })
        );

        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 2, "seen ids must not be delivered again");
        assert!(report.events.is_empty());
        assert_eq!(report.unread, 3);
    }

    #[test]
    fn already_read_new_ids_are_recorded_but_not_toasted() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 0, vec![]),
            snapshot("user-a", 0, vec![item("read-on-another-device", false)]),
        ]);
        let mut sink = FakeSink::ok();
        poller.poll_once(&mut source, &mut sink, now);
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 0);
        assert!(report.events.is_empty());
        assert_eq!(poller.seen_count(), 1);
    }

    #[test]
    fn logout_clears_dedupe_unread_and_baseline() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 4, vec![item("n1", true)]),
            snapshot("user-a", 4, vec![item("n1", true)]),
        ]);
        let mut sink = FakeSink::ok();
        poller.poll_once(&mut source, &mut sink, now);
        // 本地 token 已消失（登出）：不发请求，直接清空。
        let mut signed_out = FakeSource::signed_out();
        let report = poller.poll_once(&mut signed_out, &mut sink, now);
        assert_eq!(report.unread, 0);
        assert!(report.unread_changed);
        assert_eq!(poller.seen_count(), 0);
        assert!(!poller.is_baseline_done());
        assert_eq!(poller.user_id(), None);
        assert!(matches!(
            report.events.as_slice(),
            [PollEvent::SignedOut { cleared_unread: 4 }]
        ));
        // 再次登出不会重复产生事件。
        let report = poller.poll_once(&mut signed_out, &mut sink, now);
        assert!(report.events.is_empty());
        assert!(!report.unread_changed);

        // 重新登录后同一用户的旧通知被视为历史（基线），不会补发 toast。
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 0);
        assert!(report.events.contains(&PollEvent::Baseline { count: 1 }));
        assert!(
            report
                .events
                .contains(&PollEvent::UnreadChanged { from: 0, to: 4 })
        );
    }

    #[test]
    fn explicit_unauthenticated_fetch_also_clears_state() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 1, vec![item("n1", true)]),
            FetchOutcome::SignedOut,
        ]);
        let mut sink = FakeSink::ok();
        poller.poll_once(&mut source, &mut sink, now);
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(report.unread, 0);
        assert_eq!(poller.user_id(), None);
        assert!(report.unread_changed);
    }

    #[test]
    fn switching_users_resets_dedupe_and_treats_the_first_snapshot_as_baseline() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 1, vec![item("a-1", true)]),
            snapshot("user-a", 1, vec![item("a-1", true)]),
            // 同一个 token 直接换成了另一个用户：id 与未读数都不同。
            snapshot("user-b", 2, vec![item("b-1", true)]),
            snapshot("user-b", 3, vec![item("b-2", true), item("b-1", true)]),
        ]);
        let mut sink = FakeSink::ok();
        poller.poll_once(&mut source, &mut sink, now);
        poller.poll_once(&mut source, &mut sink, now);

        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(
            sink.calls, 0,
            "the new user's existing notifications are history"
        );
        assert!(report.events.contains(&PollEvent::SwitchedUser));
        assert!(report.events.contains(&PollEvent::Baseline { count: 1 }));
        assert_eq!(report.unread, 2);
        assert_eq!(poller.user_id(), Some("user-b"));
        assert_eq!(poller.seen_count(), 1);

        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 1);
        assert_eq!(report.unread, 3);
        assert_eq!(
            sink.delivered[0].dedupe_key(),
            Some("chiron-notification:b-2")
        );
    }

    #[test]
    fn delivery_failure_backs_off_and_does_not_storm_the_system() {
        let start = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 0, vec![]),
            snapshot(
                "user-a",
                3,
                vec![item("n1", true), item("n2", true), item("n3", true)],
            ),
            snapshot("user-a", 4, vec![item("n4", true), item("n1", true)]),
            snapshot(
                "user-a",
                5,
                vec![item("n5", true), item("n4", true), item("n1", true)],
            ),
            snapshot(
                "user-a",
                6,
                vec![
                    item("n6", true),
                    item("n5", true),
                    item("n4", true),
                    item("n1", true),
                ],
            ),
        ]);
        let mut sink = FakeSink::failing("notifications are unavailable: disabled");
        poller.poll_once(&mut source, &mut sink, start);
        assert_eq!(poller.unread(), 0);

        // 同一轮里第一条失败后不再继续尝试其余新通知。
        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(20));
        assert_eq!(sink.calls, 1);
        assert!(
            report
                .events
                .iter()
                .any(|event| matches!(event, PollEvent::DeliveryFailed { .. }))
        );
        assert!(
            report
                .events
                .contains(&PollEvent::DeliverySkipped { count: 2 })
        );
        assert_eq!(report.unread, 3, "unread must still reflect the server");

        // 冷却期内：新通知被记为已见，但不再调用系统 API，也不重复报失败。
        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(40));
        assert_eq!(sink.calls, 1);
        assert!(
            report
                .events
                .contains(&PollEvent::DeliverySkipped { count: 1 })
        );
        assert!(
            !report
                .events
                .iter()
                .any(|event| matches!(event, PollEvent::DeliveryFailed { .. }))
        );

        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(60));
        assert_eq!(sink.calls, 1);
        assert!(
            report
                .events
                .contains(&PollEvent::DeliverySkipped { count: 1 })
        );

        // 冷却期结束后下一条新通知才会再次尝试投递（仍然失败，但只尝试一次）。
        let report = poller.poll_once(
            &mut source,
            &mut sink,
            start + Duration::from_secs(20) + DELIVERY_BACKOFF + Duration::from_secs(1),
        );
        assert_eq!(sink.calls, 2);
        assert!(
            report
                .events
                .iter()
                .any(|event| matches!(event, PollEvent::DeliveryFailed { .. }))
        );
    }

    #[test]
    fn source_failures_keep_state_and_are_log_rate_limited() {
        let start = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 2, vec![item("n1", true)]),
            FetchOutcome::Failed("network down".to_owned()),
            FetchOutcome::Failed("network down".to_owned()),
            FetchOutcome::Failed("network down".to_owned()),
            FetchOutcome::Failed("network down".to_owned()),
            snapshot("user-a", 2, vec![item("n1", true)]),
            FetchOutcome::Failed("network down".to_owned()),
        ]);
        let mut sink = FakeSink::ok();
        poller.poll_once(&mut source, &mut sink, start);

        let mut failure_events = 0;
        for tick in 1..=3 {
            let report = poller.poll_once(
                &mut source,
                &mut sink,
                start + Duration::from_secs(20 * tick),
            );
            failure_events += report
                .events
                .iter()
                .filter(|event| matches!(event, PollEvent::SourceFailed { .. }))
                .count();
            assert_eq!(
                report.unread, 2,
                "a failed poll keeps the last known unread count"
            );
            assert!(!report.unread_changed);
        }
        assert_eq!(
            failure_events, 1,
            "repeated failures must not flood the log"
        );
        // 第 4 次失败（t+80s）距首次失败日志（t+20s）已 60 秒，允许再记录一次。
        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(80));
        assert!(matches!(
            report.events.as_slice(),
            [PollEvent::SourceFailed { .. }]
        ));
        assert_eq!(report.unread, 2);
        assert_eq!(sink.calls, 0);
        assert!(poller.is_baseline_done());

        // 恢复后同一快照没有新 id 也没有新事件。
        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(100));
        assert!(report.events.is_empty());
        assert!(!report.unread_changed);

        // 恢复后再次失败：距上次失败日志已超过间隔，会再记录一次。
        let report = poller.poll_once(&mut source, &mut sink, start + Duration::from_secs(200));
        assert!(matches!(
            report.events.as_slice(),
            [PollEvent::SourceFailed { .. }]
        ));
    }

    #[test]
    fn failed_first_poll_still_establishes_baseline_on_recovery() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            FetchOutcome::Failed("temporary failure".to_owned()),
            snapshot("user-a", 1, vec![item("old", true)]),
        ]);
        let mut sink = FakeSink::ok();
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert!(matches!(
            report.events.as_slice(),
            [PollEvent::SourceFailed { .. }]
        ));
        assert!(!poller.is_baseline_done());
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(
            sink.calls, 0,
            "the first successful snapshot is still a baseline"
        );
        assert!(report.events.contains(&PollEvent::Baseline { count: 1 }));
    }

    #[test]
    fn suppressed_deliveries_are_not_reported_as_submitted() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([
            snapshot("user-a", 0, vec![]),
            snapshot("user-a", 1, vec![item("n1", true)]),
        ]);
        let mut sink = FakeSink::ok();
        sink.results.push_back(DeliveryResult::Suppressed);
        poller.poll_once(&mut source, &mut sink, now);
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(sink.calls, 1);
        assert!(
            !report
                .events
                .iter()
                .any(|event| matches!(event, PollEvent::Delivered { .. }))
        );
    }

    #[test]
    fn unread_saturates_at_u32_max() {
        let now = Instant::now();
        let mut poller = NotificationPoller::new();
        let mut source = FakeSource::new([snapshot("user-a", u64::MAX, vec![])]);
        let mut sink = FakeSink::ok();
        let report = poller.poll_once(&mut source, &mut sink, now);
        assert_eq!(report.unread, u32::MAX);
    }

    #[test]
    fn notification_text_is_sanitized_truncated_and_validatable() {
        let mut source_item = item("n1", true);
        source_item.kind = "future_kind".to_owned();
        source_item.detail = Some(format!("line1\r\nline2\u{7}{}", "x".repeat(2000)));
        source_item.session_id = format!("session\t{}", "s".repeat(1000));
        let notification = notification_for_item(&source_item);

        assert_eq!(notification.title(), "Chiron · 系统通知");
        assert!(notification.title().chars().count() <= MAX_TITLE_CHARS);
        assert!(notification.body().chars().count() <= MAX_BODY_CHARS);
        assert!(!notification.body().contains('\r'));
        assert!(!notification.body().contains('\u{7}'));
        assert!(notification.body().contains('\n'));
        notification
            .validate()
            .expect("constructed notification must meet the platform limits");
        let key = notification.dedupe_key().expect("dedupe key");
        assert!(key.chars().count() <= MAX_DEDUPE_KEY_CHARS);
        assert!(key.starts_with(DEDUPE_KEY_PREFIX));
    }

    #[test]
    fn notification_defaults_are_used_when_detail_is_missing_or_blank() {
        let mut source_item = item("n1", true);
        source_item.detail = None;
        source_item.kind = chiron_client::NOTIFICATION_KIND_TURN_INTERRUPTED.to_owned();
        let notification = notification_for_item(&source_item);
        assert_eq!(notification.title(), "Chiron · 回合被中断");
        assert!(notification.body().contains("会话 session-1"));
        notification.validate().expect("valid notification");

        let mut unknown = item("n2", true);
        unknown.kind = "future_kind".to_owned();
        unknown.detail = Some(" \r\n\t ".to_owned());
        let notification = notification_for_item(&unknown);
        notification
            .validate()
            .expect("blank detail must fall back to the generic body");
        assert_eq!(notification.title(), "Chiron · 系统通知");
    }
}
