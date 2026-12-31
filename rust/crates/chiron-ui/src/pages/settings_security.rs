//! 本地免密登录（`local_bootstrap`）的 Settings 安全区：数据源、状态机与三语文案（P0-5B）。
//!
//! 约束：
//! - 只读取并修改运行时设置中的 `local_bootstrap` 一个键；其他键的值不会进入本模块的模型
//!   或界面。DTO 只保留该键必要的 effective/stored/default/source/restart/revision 字段；
//! - 没有 client/source 时是 [`LocalBootstrapState::NotProvided`]，读取被 401/403 拒绝时是
//!   [`LocalBootstrapState::Failed`]；两者都不显示开关、不伪造值；
//! - 每次切换都先进入本地确认（开启与关闭都要确认），确认后才发出带 `expectedRevision`
//!   的 CAS 更新；只有服务端返回的视图才会成为新的显示值；
//! - 保存返回后如实显示服务端返回的 effective/stored/pending：待重启时绝不显示为已生效；
//! - 409 返回 [`SecuritySaveFollowUp::Refresh`]，由页面重新读取最新值并保留冲突提示；
//! - 文案在本模块内三语维护，不改共享 `i18n.rs`；不依赖 GPUI，全部状态迁移都可单测。

use std::sync::Arc;

use chiron_client::{ChironClient, ClientError, RuntimeSettingView, RuntimeSettingsView};
use serde_json::Value;

use super::{SettingsError, SettingsErrorKind, SettingsFuture};
use crate::i18n::Lang;

/// 运行时设置中控制本地 owner 免密登录的键。
pub const LOCAL_BOOTSTRAP_KEY: &str = "local_bootstrap";

// ---------------------------------------------------------------------------
// 值模型
// ---------------------------------------------------------------------------

/// 值的来源，与服务端 `source` 字段一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSettingSource {
    /// 编译默认值。
    Default,
    /// 启动配置（含环境变量/配置文件）。
    Config,
    /// 数据库中的运行时覆盖值。
    Database,
}

/// `local_bootstrap` 的受限视图：只含该键的必要字段，不含其他设置值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBootstrapView {
    /// 当前进程实际生效的值（是否允许本地 owner 免密）。
    pub effective: bool,
    /// 已持久化的值（无覆盖时即启动配置值）；重启后生效的就是它。
    pub stored: bool,
    /// 编译默认值。
    pub default: bool,
    /// 值来源。
    pub source: RuntimeSettingSource,
    /// 修改此键是否需要重启。
    pub requires_restart: bool,
    /// 是否存在已保存但尚未生效的重启项。
    pub restart_pending: bool,
    /// 持久化修订号，用作 CAS 的 `expectedRevision`。
    pub revision: u64,
    /// 最近一次持久化的 Unix 毫秒时间戳。
    pub updated_at: Option<i64>,
}

impl LocalBootstrapView {
    /// 仅接受 `key == local_bootstrap` 且三个值都是布尔、来源已知的视图；其余返回 `None`，
    /// 由调用方当作不可识别的响应处理，绝不猜测。
    pub fn from_setting(setting: &RuntimeSettingView) -> Option<Self> {
        if setting.key != LOCAL_BOOTSTRAP_KEY {
            return None;
        }
        let source = match setting.source.as_str() {
            "default" => RuntimeSettingSource::Default,
            "config" => RuntimeSettingSource::Config,
            "database" => RuntimeSettingSource::Database,
            _ => return None,
        };
        Some(Self {
            effective: setting.effective.as_bool()?,
            stored: setting.stored.as_bool()?,
            default: setting.default.as_bool()?,
            source,
            requires_restart: setting.requires_restart,
            restart_pending: setting.restart_pending,
            revision: setting.revision,
            updated_at: setting.updated_at,
        })
    }

    /// 从完整的运行时设置列表中只取出 `local_bootstrap`；其它键的值不会进入模型。
    pub fn from_settings(settings: &RuntimeSettingsView) -> Option<Self> {
        settings
            .settings
            .iter()
            .find(|setting| setting.key == LOCAL_BOOTSTRAP_KEY)
            .and_then(Self::from_setting)
    }

    /// 切换按钮要提交的目标值：翻转已保存的值。
    pub fn next_value(&self) -> bool {
        !self.stored
    }

    /// 已保存值与当前生效值是否不一致（或服务端明确报告 restartPending）。
    pub fn pending_restart(&self) -> bool {
        self.restart_pending || self.effective != self.stored
    }
}

/// 保存成功后应显示的提示键：待重启时只说明“已保存、尚未生效”。
pub fn saved_notice(view: &LocalBootstrapView) -> SecurityText {
    if view.pending_restart() {
        if view.stored {
            SecurityText::SavedPendingEnable
        } else {
            SecurityText::SavedPendingDisable
        }
    } else if view.effective {
        SecurityText::SavedEnabled
    } else {
        SecurityText::SavedDisabled
    }
}

/// 切换按钮的文案键。有待重启的差异时，保存会把已保存值改成当前生效值（即取消待生效修改），
/// 所以按钮明确写“取消待重启的…”，而不是简单写“开启/关闭”。
pub fn toggle_action_notice(view: &LocalBootstrapView) -> SecurityText {
    if view.pending_restart() {
        if view.stored {
            SecurityText::ToggleRevertDisable
        } else {
            SecurityText::ToggleRevertEnable
        }
    } else if view.stored {
        SecurityText::ToggleDisable
    } else {
        SecurityText::ToggleEnable
    }
}

/// 把 Unix 毫秒格式化为 UTC 时间（`YYYY-MM-DD HH:MM:SS UTC`）；`None` 表示从未持久化。
pub fn format_updated_at(updated_at: Option<i64>) -> Option<String> {
    let millis = updated_at?;
    let days = millis.div_euclid(86_400_000);
    let millis_of_day = millis.rem_euclid(86_400_000);
    let seconds = millis_of_day / 1_000;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds / 3_600;
    let minute = (seconds % 3_600) / 60;
    let second = seconds % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC"
    ))
}

/// 由 Unix 天数换算公历日期（Howard Hinnant 的 civil_from_days 算法，纯整数、与平台无关）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ---------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------

/// `local_bootstrap` 的真实数据源（生产环境由 [`ClientLocalBootstrapSource`] 适配）。
pub trait LocalBootstrapSettingsSource: Send + Sync {
    /// `GET /v1/admin/settings`，只返回 `local_bootstrap` 的受限视图。
    fn get_local_bootstrap<'a>(
        &'a self,
    ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>>;
    /// `PUT /v1/admin/settings/local_bootstrap`，携带 `expectedRevision` 做 CAS。
    fn update_local_bootstrap<'a>(
        &'a self,
        enabled: bool,
        expected_revision: u64,
    ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>>;
}

fn invalid_local_bootstrap() -> ClientError {
    ClientError::InvalidResponse(
        "local_bootstrap runtime setting is missing or malformed".to_owned(),
    )
}

/// 用真实 `ChironClient` 读写 `local_bootstrap`。
pub struct ClientLocalBootstrapSource(Arc<dyn ChironClient>);

impl ClientLocalBootstrapSource {
    /// 包装一个真实客户端。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self(client)
    }
}

impl LocalBootstrapSettingsSource for ClientLocalBootstrapSource {
    fn get_local_bootstrap<'a>(
        &'a self,
    ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>> {
        Box::pin(async move {
            let settings = self.0.get_runtime_settings().await?;
            LocalBootstrapView::from_settings(&settings).ok_or_else(invalid_local_bootstrap)
        })
    }

    fn update_local_bootstrap<'a>(
        &'a self,
        enabled: bool,
        expected_revision: u64,
    ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>> {
        Box::pin(async move {
            let setting = self
                .0
                .update_runtime_setting(
                    LOCAL_BOOTSTRAP_KEY,
                    Value::Bool(enabled),
                    expected_revision,
                )
                .await?;
            LocalBootstrapView::from_setting(&setting).ok_or_else(invalid_local_bootstrap)
        })
    }
}

// ---------------------------------------------------------------------------
// 页面状态机
// ---------------------------------------------------------------------------

/// 安全区的当前状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalBootstrapState {
    /// 没有可用的 client/source：不显示开关，也不伪造值。
    NotProvided,
    /// 正在读取（或 409 后正在刷新）最新值。
    Loading,
    /// 已读到服务端返回的真实值。
    Ready(LocalBootstrapView),
    /// 读取失败（401/403/400/503/…）。不保留旧值，避免把过期值当成当前值。
    Failed(SettingsError),
}

/// 一次已确认的保存请求：页面按这些字段调用数据源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalBootstrapSave {
    /// 仅本次保存有效的令牌。
    pub token: u64,
    /// 要写入的值（翻转已保存值）。
    pub enabled: bool,
    /// 观察到并提交给服务端的修订号。
    pub expected_revision: u64,
}

/// 保存结果对页面的后续要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecuritySaveFollowUp {
    /// 无需额外动作。
    None,
    /// 409 冲突：页面应重新读取设置以展示最新值（并保留冲突提示）。
    Refresh,
}

/// `local_bootstrap` 安全区的状态机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBootstrapModel {
    state: LocalBootstrapState,
    generation: u64,
    load_in_flight: Option<u64>,
    save_in_flight: Option<u64>,
    confirmation: Option<bool>,
    save_error: Option<SettingsError>,
    saved: bool,
}

impl LocalBootstrapModel {
    /// `source_available == false` 时进入 `NotProvided`；否则从 `Loading` 开始，等待
    /// [`Self::begin_load`] 的结果。
    pub fn new(source_available: bool) -> Self {
        Self {
            state: if source_available {
                LocalBootstrapState::Loading
            } else {
                LocalBootstrapState::NotProvided
            },
            generation: 0,
            load_in_flight: None,
            save_in_flight: None,
            confirmation: None,
            save_error: None,
            saved: false,
        }
    }

    /// 当前状态。
    pub fn state(&self) -> &LocalBootstrapState {
        &self.state
    }

    /// 当前已确认的服务端视图；只在 `Ready` 时存在。
    pub fn view(&self) -> Option<&LocalBootstrapView> {
        match &self.state {
            LocalBootstrapState::Ready(view) => Some(view),
            _ => None,
        }
    }

    /// 正在等待用户确认的切换目标值。
    pub fn confirmation_target(&self) -> Option<bool> {
        self.confirmation
    }

    /// 保存请求是否在途（界面据此禁用控件并显示“正在保存”）。
    pub fn is_saving(&self) -> bool {
        self.save_in_flight.is_some()
    }

    /// 最近一次保存是否由服务端确认成功（仅在当前视图仍有效时有意义）。
    pub fn saved(&self) -> bool {
        self.saved
    }

    /// 最近一次保存失败的分类错误；成功、发起新操作或手动刷新后清除。
    pub fn save_error(&self) -> Option<&SettingsError> {
        self.save_error.as_ref()
    }

    /// 当前是否允许用户发起一次新的切换：必须已读到真实值、没有读取/保存在途、
    /// 没有待确认的切换，且保存没有被 401/403 拒绝（普通用户只读）。
    pub fn can_request_change(&self) -> bool {
        matches!(self.state, LocalBootstrapState::Ready(_))
            && self.load_in_flight.is_none()
            && self.save_in_flight.is_none()
            && self.confirmation.is_none()
            && !self.save_error.as_ref().is_some_and(|error| {
                error.requires_auth() || error.kind() == SettingsErrorKind::Forbidden
            })
    }

    fn start_load(&mut self, keep_conflict_notice: bool) -> Option<u64> {
        if matches!(self.state, LocalBootstrapState::NotProvided)
            || self.load_in_flight.is_some()
            || self.save_in_flight.is_some()
        {
            return None;
        }
        if !keep_conflict_notice || !self.save_error.as_ref().is_some_and(is_conflict) {
            self.save_error = None;
        }
        self.confirmation = None;
        self.saved = false;
        self.generation = self.generation.wrapping_add(1);
        let token = self.generation;
        self.load_in_flight = Some(token);
        self.state = LocalBootstrapState::Loading;
        Some(token)
    }

    /// 开始（或重试）读取；清除旧的保存提示与失败信息。返回供 [`Self::apply_load`] 使用的令牌。
    pub fn begin_load(&mut self) -> Option<u64> {
        self.start_load(false)
    }

    /// 409 之后的自动刷新：保留冲突提示，直到用户发起下一次操作或手动刷新。
    pub fn begin_refresh(&mut self) -> Option<u64> {
        self.start_load(true)
    }

    /// 应用读取结果；过期令牌返回 `false` 且不改动任何状态。409 冲突刷新返回的新视图
    /// 会保留此前的冲突提示，供界面继续说明冲突原因。
    pub fn apply_load(
        &mut self,
        token: u64,
        result: Result<LocalBootstrapView, SettingsError>,
    ) -> bool {
        if self.load_in_flight != Some(token) {
            return false;
        }
        self.load_in_flight = None;
        self.saved = false;
        self.confirmation = None;
        match result {
            Ok(view) => {
                if !self.save_error.as_ref().is_some_and(is_conflict) {
                    self.save_error = None;
                }
                self.state = LocalBootstrapState::Ready(view);
            }
            Err(error) => {
                self.state = LocalBootstrapState::Failed(error);
            }
        }
        true
    }

    /// 用户点击切换：只在可编辑且已读到真实值时进入确认；返回待确认的目标值。
    pub fn request_toggle(&mut self) -> Option<bool> {
        if !self.can_request_change() {
            return None;
        }
        let target = match &self.state {
            LocalBootstrapState::Ready(view) => view.next_value(),
            _ => return None,
        };
        self.confirmation = Some(target);
        self.save_error = None;
        self.saved = false;
        Some(target)
    }

    /// 取消待确认的切换。
    pub fn cancel_confirmation(&mut self) -> bool {
        self.confirmation.take().is_some()
    }

    /// 用户明确确认后，生成带 `expectedRevision` 的保存请求；没有确认或已有请求在途时返回
    /// `None`。确认后目标值被锁定，直到保存结果返回。
    pub fn begin_save(&mut self) -> Option<LocalBootstrapSave> {
        if self.load_in_flight.is_some() || self.save_in_flight.is_some() {
            return None;
        }
        let enabled = self.confirmation?;
        let LocalBootstrapState::Ready(view) = &self.state else {
            return None;
        };
        let expected_revision = view.revision;
        self.generation = self.generation.wrapping_add(1);
        let token = self.generation;
        self.save_in_flight = Some(token);
        self.confirmation = None;
        self.save_error = None;
        self.saved = false;
        Some(LocalBootstrapSave {
            token,
            enabled,
            expected_revision,
        })
    }

    /// 应用保存结果；过期令牌返回 [`SecuritySaveFollowUp::None`] 且不改动状态。
    ///
    /// 成功时只采用服务端返回的视图；409 时保留旧视图并返回刷新要求；其它失败保留旧视图
    /// 并记录错误（401/403 之后控件只读，直到手动刷新）。
    pub fn apply_save(
        &mut self,
        token: u64,
        result: Result<LocalBootstrapView, SettingsError>,
    ) -> SecuritySaveFollowUp {
        if self.save_in_flight != Some(token) {
            return SecuritySaveFollowUp::None;
        }
        self.save_in_flight = None;
        self.confirmation = None;
        match result {
            Ok(view) => {
                self.state = LocalBootstrapState::Ready(view);
                self.save_error = None;
                self.saved = true;
                SecuritySaveFollowUp::None
            }
            Err(error) => {
                self.saved = false;
                let conflict = is_conflict(&error);
                self.save_error = Some(error);
                if conflict {
                    SecuritySaveFollowUp::Refresh
                } else {
                    SecuritySaveFollowUp::None
                }
            }
        }
    }
}

fn is_conflict(error: &SettingsError) -> bool {
    error.status() == Some(409)
}

// ---------------------------------------------------------------------------
// 三语展示文案
// ---------------------------------------------------------------------------

/// 安全区使用的文案键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityText {
    SectionTitle,
    SectionDescription,
    NoSourceTitle,
    NoSourceHint,
    Loading,
    Refresh,
    Retry,
    Saving,
    ToggleEnable,
    ToggleDisable,
    ToggleRevertEnable,
    ToggleRevertDisable,
    SavedEnabled,
    SavedDisabled,
    SavedPendingEnable,
    SavedPendingDisable,
    RiskEnabled,
    RiskDisabled,
    RiskRemote,
    PrivacyNote,
    PendingNoticeEnable,
    PendingNoticeDisable,
    RequiresRestartNote,
    EffectiveLabel,
    StoredLabel,
    DefaultLabel,
    SourceLabel,
    RequiresRestartLabel,
    RestartPendingLabel,
    RevisionLabel,
    UpdatedAtLabel,
    ValueEffectiveEnabled,
    ValueEffectiveDisabled,
    ValueOn,
    ValueOff,
    SourceDefault,
    SourceConfig,
    SourceDatabase,
    Yes,
    No,
    NeverSaved,
    ConfirmEnableTitle,
    ConfirmEnableBody,
    ConfirmDisableTitle,
    ConfirmDisableBody,
    ConfirmEnableButton,
    ConfirmDisableButton,
    Cancel,
    ConfirmCasNote,
    ConfirmPendingClearsNote,
    SaveFailedPrefix,
    ErrorUnauthorized,
    ErrorUnauthorizedHint,
    ErrorForbidden,
    ErrorForbiddenHint,
    ErrorBadRequest,
    ErrorBadRequestHint,
    ErrorConflict,
    ErrorConflictHint,
    ErrorUnavailable,
    ErrorUnavailableHint,
    ErrorUnsupported,
    ErrorUnsupportedHint,
    ErrorServer,
    ErrorServerHint,
    ErrorNetwork,
    ErrorNetworkHint,
    ErrorInvalid,
    ErrorInvalidHint,
    ErrorTooLarge,
    ErrorTooLargeHint,
    ErrorUnexpected,
    ErrorUnexpectedHint,
}

impl SecurityText {
    /// 测试用：遍历全部文案键，确保三语齐全且互不相同。
    #[cfg(test)]
    pub const ALL: &'static [SecurityText] = &[
        Self::SectionTitle,
        Self::SectionDescription,
        Self::NoSourceTitle,
        Self::NoSourceHint,
        Self::Loading,
        Self::Refresh,
        Self::Retry,
        Self::Saving,
        Self::ToggleEnable,
        Self::ToggleDisable,
        Self::ToggleRevertEnable,
        Self::ToggleRevertDisable,
        Self::SavedEnabled,
        Self::SavedDisabled,
        Self::SavedPendingEnable,
        Self::SavedPendingDisable,
        Self::RiskEnabled,
        Self::RiskDisabled,
        Self::RiskRemote,
        Self::PrivacyNote,
        Self::PendingNoticeEnable,
        Self::PendingNoticeDisable,
        Self::RequiresRestartNote,
        Self::EffectiveLabel,
        Self::StoredLabel,
        Self::DefaultLabel,
        Self::SourceLabel,
        Self::RequiresRestartLabel,
        Self::RestartPendingLabel,
        Self::RevisionLabel,
        Self::UpdatedAtLabel,
        Self::ValueEffectiveEnabled,
        Self::ValueEffectiveDisabled,
        Self::ValueOn,
        Self::ValueOff,
        Self::SourceDefault,
        Self::SourceConfig,
        Self::SourceDatabase,
        Self::Yes,
        Self::No,
        Self::NeverSaved,
        Self::ConfirmEnableTitle,
        Self::ConfirmEnableBody,
        Self::ConfirmDisableTitle,
        Self::ConfirmDisableBody,
        Self::ConfirmEnableButton,
        Self::ConfirmDisableButton,
        Self::Cancel,
        Self::ConfirmCasNote,
        Self::ConfirmPendingClearsNote,
        Self::SaveFailedPrefix,
        Self::ErrorUnauthorized,
        Self::ErrorUnauthorizedHint,
        Self::ErrorForbidden,
        Self::ErrorForbiddenHint,
        Self::ErrorBadRequest,
        Self::ErrorBadRequestHint,
        Self::ErrorConflict,
        Self::ErrorConflictHint,
        Self::ErrorUnavailable,
        Self::ErrorUnavailableHint,
        Self::ErrorUnsupported,
        Self::ErrorUnsupportedHint,
        Self::ErrorServer,
        Self::ErrorServerHint,
        Self::ErrorNetwork,
        Self::ErrorNetworkHint,
        Self::ErrorInvalid,
        Self::ErrorInvalidHint,
        Self::ErrorTooLarge,
        Self::ErrorTooLargeHint,
        Self::ErrorUnexpected,
        Self::ErrorUnexpectedHint,
    ];
}

const SECURITY_TEXT: &[(SecurityText, [&str; 3])] = &[
    (
        SecurityText::SectionTitle,
        [
            "本地免密登录",
            "Local passwordless sign-in",
            "تسجيل الدخول المحلي دون كلمة مرور",
        ],
    ),
    (
        SecurityText::SectionDescription,
        [
            "控制本地 owner 是否可以通过 local_bootstrap 免密进入。这里只读取并修改这一个键，值来自服务端。",
            "Controls whether the local owner can sign in without a password through local_bootstrap. Only this key is read and changed here, using server values.",
            "يتحكم في إمكانية دخول المالك المحلي دون كلمة مرور عبر local_bootstrap. يُقرأ هذا المفتاح فقط ويُعدَّل هنا وفق قيم الخادم.",
        ],
    ),
    (
        SecurityText::NoSourceTitle,
        [
            "无法读取本地免密登录设置",
            "Local passwordless sign-in settings are unavailable",
            "تعذّرت قراءة إعدادات الدخول المحلي دون كلمة مرور",
        ],
    ),
    (
        SecurityText::NoSourceHint,
        [
            "当前没有可用的客户端连接；不显示开关，也不会伪造设置值。",
            "No client connection is available, so no switch or setting value is shown.",
            "لا يتوفر اتصال عميل حاليًا؛ لذلك لا يُعرض مفتاح ولا تُختلق أي قيمة.",
        ],
    ),
    (
        SecurityText::Loading,
        [
            "正在读取本地免密登录设置…",
            "Loading local passwordless sign-in settings…",
            "جارٍ تحميل إعدادات الدخول المحلي دون كلمة مرور…",
        ],
    ),
    (SecurityText::Refresh, ["刷新", "Refresh", "تحديث"]),
    (SecurityText::Retry, ["重试", "Retry", "إعادة المحاولة"]),
    (
        SecurityText::Saving,
        [
            "正在保存并等待服务端确认…",
            "Saving and waiting for server confirmation…",
            "جارٍ الحفظ وانتظار تأكيد الخادم…",
        ],
    ),
    (
        SecurityText::ToggleEnable,
        [
            "开启本地免密登录",
            "Enable local passwordless sign-in",
            "تفعيل الدخول المحلي دون كلمة مرور",
        ],
    ),
    (
        SecurityText::ToggleDisable,
        [
            "关闭本地免密登录",
            "Disable local passwordless sign-in",
            "تعطيل الدخول المحلي دون كلمة مرور",
        ],
    ),
    (
        SecurityText::ToggleRevertEnable,
        [
            "取消待重启的关闭（保存为开启）",
            "Cancel the pending disable (save as on)",
            "إلغاء التعطيل المنتظر (الحفظ على التفعيل)",
        ],
    ),
    (
        SecurityText::ToggleRevertDisable,
        [
            "取消待重启的开启（保存为关闭）",
            "Cancel the pending enable (save as off)",
            "إلغاء التفعيل المنتظر (الحفظ على التعطيل)",
        ],
    ),
    (
        SecurityText::SavedEnabled,
        [
            "已生效：本地 owner 现在可以免密登录。",
            "In effect: the local owner can now sign in without a password.",
            "سارٍ الآن: يمكن للمالك المحلي تسجيل الدخول دون كلمة مرور.",
        ],
    ),
    (
        SecurityText::SavedDisabled,
        [
            "已生效：本地免密登录已关闭，本地 owner 需要密码或其他登录方式。",
            "In effect: local passwordless sign-in is off; the local owner needs a password or another sign-in method.",
            "سارٍ الآن: الدخول المحلي دون كلمة مرور معطّل، ويحتاج المالك المحلي إلى كلمة مرور أو طريقة دخول أخرى.",
        ],
    ),
    (
        SecurityText::SavedPendingEnable,
        [
            "已保存，但尚未生效：需要重启后才会允许本地免密登录。",
            "Saved, but not yet in effect: local passwordless sign-in will be allowed only after a restart.",
            "تم الحفظ لكنه لم يسرِ بعد: لن يُسمح بالدخول المحلي دون كلمة مرور إلا بعد إعادة التشغيل.",
        ],
    ),
    (
        SecurityText::SavedPendingDisable,
        [
            "已保存，但尚未生效：需要重启后才会关闭本地免密登录，当前仍然允许。",
            "Saved, but not yet in effect: local passwordless sign-in will be disabled only after a restart; it is still allowed now.",
            "تم الحفظ لكنه لم يسرِ بعد: لن يُعطَّل الدخول المحلي دون كلمة مرور إلا بعد إعادة التشغيل، ولا يزال مسموحًا الآن.",
        ],
    ),
    (
        SecurityText::RiskEnabled,
        [
            "开启后，本机同一系统用户下的任何进程都可以无需密码进入本地 owner，并可使用该账号的数据与操作。仅在信任本机全部同用户进程时开启。",
            "When enabled, any process on this machine running as the same system user can enter the local owner account without a password and use that account's data and actions. Enable only if you trust every same-user process on this machine.",
            "عند التفعيل، يمكن لأي عملية على هذا الجهاز تعمل باسم مستخدم النظام نفسه أن تدخل حساب المالك المحلي دون كلمة مرور وتستخدم بياناته وإجراءاته. فعّله فقط إن كنت تثق بكل العمليات التي تعمل باسم المستخدم نفسه.",
        ],
    ),
    (
        SecurityText::RiskDisabled,
        [
            "关闭后，本地 owner 需要密码或其他已配置的登录方式；若尚未设置，可能无法再以免密方式登录，并可能影响当前或后续的本地登录。",
            "When disabled, the local owner needs a password or another configured sign-in method. If none is set up, passwordless access will no longer work and current or later local sign-ins may be affected.",
            "عند التعطيل، يحتاج المالك المحلي إلى كلمة مرور أو طريقة دخول أخرى مُعدّة. إن لم تكن هناك طريقة متاحة، فلن يعمل الدخول دون كلمة مرور وقد يتأثر الدخول المحلي الحالي أو اللاحق.",
        ],
    ),
    (
        SecurityText::RiskRemote,
        [
            "远程来源始终不能使用本地免密登录；chiron-server 服务端也会强制关闭该开关。",
            "Remote origins can never use local passwordless sign-in; the chiron-server also forces this switch off.",
            "لا يمكن للمصادر البعيدة استخدام الدخول المحلي دون كلمة مرور إطلاقًا؛ كما يفرض خادم chiron-server إيقاف هذا المفتاح.",
        ],
    ),
    (
        SecurityText::PrivacyNote,
        [
            "此区域只展示 local_bootstrap 一个键；其他运行时设置的值不会显示在这里。",
            "This section shows only the local_bootstrap key; values of other runtime settings are not displayed here.",
            "يعرض هذا القسم المفتاح local_bootstrap فقط؛ ولا تُعرض هنا قيم إعدادات التشغيل الأخرى.",
        ],
    ),
    (
        SecurityText::PendingNoticeEnable,
        [
            "已保存为开启，但当前尚未生效；重启服务后本地 owner 才能免密登录。",
            "Saved as enabled but not yet in effect; the local owner can sign in without a password only after the service restarts.",
            "محفوظ على التفعيل لكنه غير سارٍ بعد؛ لا يمكن للمالك المحلي الدخول دون كلمة مرور إلا بعد إعادة تشغيل الخدمة.",
        ],
    ),
    (
        SecurityText::PendingNoticeDisable,
        [
            "已保存为关闭，但当前仍然生效；重启服务后才会关闭本地免密登录。",
            "Saved as disabled but still in effect; local passwordless sign-in turns off only after the service restarts.",
            "محفوظ على التعطيل لكنه لا يزال ساريًا؛ لا يُعطَّل الدخول المحلي دون كلمة مرور إلا بعد إعادة تشغيل الخدمة.",
        ],
    ),
    (
        SecurityText::RequiresRestartNote,
        [
            "此设置修改后需要重启服务才会生效；以服务端返回的当前生效状态为准。",
            "Changes to this setting take effect only after the service restarts; trust the currently effective state returned by the server.",
            "لا تسري تغييرات هذا الإعداد إلا بعد إعادة تشغيل الخدمة؛ اعتمد على الحالة السارية التي يعيدها الخادم.",
        ],
    ),
    (
        SecurityText::EffectiveLabel,
        ["当前生效", "Currently effective", "الساري الآن"],
    ),
    (
        SecurityText::StoredLabel,
        ["已保存的值", "Stored value", "القيمة المحفوظة"],
    ),
    (
        SecurityText::DefaultLabel,
        [
            "编译默认值",
            "Compiled default",
            "القيمة الافتراضية المترجمة",
        ],
    ),
    (
        SecurityText::SourceLabel,
        ["值来源", "Value source", "مصدر القيمة"],
    ),
    (
        SecurityText::RequiresRestartLabel,
        ["修改需要重启", "Requires restart", "يتطلب إعادة تشغيل"],
    ),
    (
        SecurityText::RestartPendingLabel,
        ["待重启生效", "Restart pending", "بانتظار إعادة التشغيل"],
    ),
    (
        SecurityText::RevisionLabel,
        ["修订号（CAS）", "Revision (CAS)", "رقم المراجعة (CAS)"],
    ),
    (
        SecurityText::UpdatedAtLabel,
        ["最后保存（UTC）", "Last saved (UTC)", "آخر حفظ (UTC)"],
    ),
    (
        SecurityText::ValueEffectiveEnabled,
        [
            "允许（本地 owner 可免密登录）",
            "Allowed (local owner can sign in without a password)",
            "مسموح (يمكن للمالك المحلي الدخول دون كلمة مرور)",
        ],
    ),
    (
        SecurityText::ValueEffectiveDisabled,
        [
            "不允许（需要密码或其他登录方式）",
            "Not allowed (password or another sign-in method required)",
            "غير مسموح (يلزم إدخال كلمة مرور أو طريقة دخول أخرى)",
        ],
    ),
    (SecurityText::ValueOn, ["开启", "On", "مفعّل"]),
    (SecurityText::ValueOff, ["关闭", "Off", "معطّل"]),
    (
        SecurityText::SourceDefault,
        ["默认值", "Default", "القيمة الافتراضية"],
    ),
    (
        SecurityText::SourceConfig,
        ["配置文件", "Config file", "ملف الإعدادات"],
    ),
    (
        SecurityText::SourceDatabase,
        [
            "数据库（运行时修改）",
            "Database (runtime override)",
            "قاعدة البيانات (تعديل وقت التشغيل)",
        ],
    ),
    (SecurityText::Yes, ["是", "Yes", "نعم"]),
    (SecurityText::No, ["否", "No", "لا"]),
    (
        SecurityText::NeverSaved,
        [
            "尚未保存（未写入数据库）",
            "Never saved (no database override)",
            "لم يُحفظ بعد (لا تجاوز في قاعدة البيانات)",
        ],
    ),
    (
        SecurityText::ConfirmEnableTitle,
        [
            "确认开启本地免密登录？",
            "Enable local passwordless sign-in?",
            "هل تريد تفعيل الدخول المحلي دون كلمة مرور؟",
        ],
    ),
    (
        SecurityText::ConfirmEnableBody,
        [
            "开启后，本机同一系统用户下的任何进程都可以无需密码进入本地 owner 账号。请确认这台机器由你独占信任。",
            "After enabling, any process running as the same system user on this machine can enter the local owner account without a password. Confirm only if you trust this machine and every same-user process.",
            "بعد التفعيل، يمكن لأي عملية تعمل باسم مستخدم النظام نفسه على هذا الجهاز دخول حساب المالك المحلي دون كلمة مرور. أكّد فقط إذا كنت تثق بهذا الجهاز وبكل العمليات التي تعمل باسم المستخدم نفسه.",
        ],
    ),
    (
        SecurityText::ConfirmDisableTitle,
        [
            "确认关闭本地免密登录？",
            "Disable local passwordless sign-in?",
            "هل تريد تعطيل الدخول المحلي دون كلمة مرور؟",
        ],
    ),
    (
        SecurityText::ConfirmDisableBody,
        [
            "关闭后，本地 owner 需要密码或其他已配置的登录方式。如果还没有可用方式，当前或后续的本地登录可能受影响；请确认你仍能登录。",
            "After disabling, the local owner needs a password or another configured sign-in method. If none is available, current or later local sign-ins may be affected; make sure you can still sign in.",
            "بعد التعطيل، يحتاج المالك المحلي إلى كلمة مرور أو طريقة دخول أخرى مُعدّة. إن لم تتوفر طريقة، فقد يتأثر الدخول المحلي الحالي أو اللاحق؛ تأكد من أنك ما زلت قادرًا على الدخول.",
        ],
    ),
    (
        SecurityText::ConfirmEnableButton,
        ["确认开启", "Enable", "تفعيل"],
    ),
    (
        SecurityText::ConfirmDisableButton,
        ["确认关闭", "Disable", "تعطيل"],
    ),
    (SecurityText::Cancel, ["取消", "Cancel", "إلغاء"]),
    (
        SecurityText::ConfirmCasNote,
        [
            "保存会附带修订号做 compare-and-swap；若期间被其他会话修改，服务端返回 409，不会覆盖对方的值。",
            "Saving sends the revision as a compare-and-swap; if another session changed it meanwhile, the server returns 409 and the other value is not overwritten.",
            "يرسل الحفظ رقم المراجعة ضمن مقارنة وتبديل؛ إذا عدّلته جلسة أخرى في الأثناء، يعيد الخادم 409 ولا تُستبدل قيمة الجلسة الأخرى.",
        ],
    ),
    (
        SecurityText::ConfirmPendingClearsNote,
        [
            "保存后将与当前生效值一致，待重启生效的差异会被取消。",
            "Saving will match the currently effective value and cancel the pending restart difference.",
            "بعد الحفظ ستطابق القيمة السارية حاليًا، وسيُلغى الفرق المنتظر لتطبيقه بعد إعادة التشغيل.",
        ],
    ),
    (
        SecurityText::SaveFailedPrefix,
        ["保存失败：", "Save failed: ", "فشل الحفظ: "],
    ),
    (
        SecurityText::ErrorUnauthorized,
        ["需要登录", "Sign-in required", "يلزم تسجيل الدخول"],
    ),
    (
        SecurityText::ErrorUnauthorizedHint,
        [
            "登录会话无效或已过期；请重新登录后重试，修改请求不会被接受。",
            "The session is invalid or expired; sign in again and retry. The change is not accepted while authentication fails.",
            "الجلسة غير صالحة أو منتهية؛ سجّل الدخول من جديد وأعد المحاولة، ولن يُقبل التغيير عند فشل المصادقة.",
        ],
    ),
    (
        SecurityText::ErrorForbidden,
        ["权限不足", "Permission denied", "صلاحيات غير كافية"],
    ),
    (
        SecurityText::ErrorForbiddenHint,
        [
            "只有管理员或 owner 的登录会话可以读取和修改此设置；普通用户、只读角色和 API key 会被拒绝。",
            "Only an administrator or owner session can read or change this setting; regular users, read-only roles and API keys are refused.",
            "جلسة المسؤول أو المالك فقط يمكنها قراءة هذا الإعداد أو تغييره؛ ويُرفض المستخدمون العاديون والأدوار للقراءة فقط ومفاتيح API.",
        ],
    ),
    (
        SecurityText::ErrorBadRequest,
        ["请求被拒绝", "Request rejected", "تم رفض الطلب"],
    ),
    (
        SecurityText::ErrorBadRequestHint,
        [
            "服务端不接受该值或请求格式，设置未被修改；请刷新后重试。",
            "The server rejected the value or request format, and the setting was not changed; refresh and try again.",
            "رفض الخادم القيمة أو صيغة الطلب، ولم يتغير الإعداد؛ حدّث الصفحة وأعد المحاولة.",
        ],
    ),
    (
        SecurityText::ErrorConflict,
        [
            "设置已被其他会话修改",
            "Setting changed by another session",
            "غيّرت جلسة أخرى الإعداد",
        ],
    ),
    (
        SecurityText::ErrorConflictHint,
        [
            "本次修改未被接受；请以重新读取到的最新值为准，确认后再操作。",
            "This change was not accepted; wait for the latest value to load, confirm it, then try again.",
            "لم يُقبل هذا التغيير؛ انتظر تحميل أحدث قيمة وتأكد منها ثم أعد المحاولة.",
        ],
    ),
    (
        SecurityText::ErrorUnavailable,
        [
            "服务暂时不可用",
            "Service unavailable",
            "الخدمة غير متاحة مؤقتًا",
        ],
    ),
    (
        SecurityText::ErrorUnavailableHint,
        [
            "服务端暂时无法处理运行时设置；请稍后刷新确认当前值后再试。",
            "The server cannot handle runtime settings right now; refresh to confirm the current value and try again later.",
            "يتعذّر على الخادم معالجة إعدادات التشغيل حاليًا؛ حدّث الصفحة لتأكيد القيمة الحالية وأعد المحاولة لاحقًا.",
        ],
    ),
    (
        SecurityText::ErrorUnsupported,
        [
            "此客户端或服务端不支持运行时设置",
            "Runtime settings are not supported by this client or server",
            "إعدادات التشغيل غير مدعومة في هذا العميل أو الخادم",
        ],
    ),
    (
        SecurityText::ErrorUnsupportedHint,
        [
            "无法读取或修改本地免密登录，也不会显示开关。",
            "Local passwordless sign-in cannot be read or changed, and no switch is shown.",
            "لا يمكن قراءة الدخول المحلي دون كلمة مرور أو تعديله، ولا يُعرض أي مفتاح.",
        ],
    ),
    (
        SecurityText::ErrorServer,
        ["服务端错误", "Server error", "خطأ في الخادم"],
    ),
    (
        SecurityText::ErrorServerHint,
        [
            "服务端处理失败；保存结果可能未确认，请刷新查看当前值后再试。",
            "The server failed; the save result may be unconfirmed, so refresh to view the current value before retrying.",
            "فشل الخادم؛ قد تكون نتيجة الحفظ غير مؤكدة، لذا حدّث الصفحة لرؤية القيمة الحالية قبل إعادة المحاولة.",
        ],
    ),
    (
        SecurityText::ErrorNetwork,
        [
            "无法连接服务器",
            "Cannot reach the server",
            "تعذّر الاتصال بالخادم",
        ],
    ),
    (
        SecurityText::ErrorNetworkHint,
        [
            "无法确认服务端是否已处理；请检查网络并刷新查看当前值后再试。",
            "Whether the server processed the request is unknown; check the network and refresh to view the current value before retrying.",
            "لا يُعرف ما إذا كان الخادم قد عالج الطلب؛ تحقّق من الشبكة وحدّث الصفحة لرؤية القيمة الحالية قبل إعادة المحاولة.",
        ],
    ),
    (
        SecurityText::ErrorInvalid,
        [
            "服务端返回的设置数据无法识别",
            "The setting data returned by the server is unrecognized",
            "بيانات الإعداد التي أعادها الخادم غير معروفة",
        ],
    ),
    (
        SecurityText::ErrorInvalidHint,
        [
            "不会显示或更改不可确认的值；请刷新后重试。",
            "Unconfirmed values are not shown or changed; refresh and try again.",
            "لا تُعرض القيم غير المؤكدة ولا تُغيَّر؛ حدّث الصفحة وأعد المحاولة.",
        ],
    ),
    (
        SecurityText::ErrorTooLarge,
        ["响应过大", "Response too large", "الاستجابة أكبر من الحد"],
    ),
    (
        SecurityText::ErrorTooLargeHint,
        [
            "服务端返回的数据超过限制，无法读取此设置；请稍后重试。",
            "The server response exceeds the limit, so this setting cannot be read; try again later.",
            "تتجاوز استجابة الخادم الحد المسموح، لذا يتعذّر قراءة هذا الإعداد؛ أعد المحاولة لاحقًا.",
        ],
    ),
    (
        SecurityText::ErrorUnexpected,
        [
            "无法确认设置状态",
            "The setting state cannot be confirmed",
            "يتعذّر تأكيد حالة الإعداد",
        ],
    ),
    (
        SecurityText::ErrorUnexpectedHint,
        [
            "无法确认设置状态；请刷新后重试。",
            "The setting state cannot be confirmed; refresh and try again.",
            "يتعذّر تأكيد حالة الإعداد؛ حدّث الصفحة وأعد المحاولة.",
        ],
    ),
];

/// 错误展示语境：读取失败，或保存失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    /// 读取 `local_bootstrap` 失败。
    Load,
    /// 保存 `local_bootstrap` 失败。
    Save,
}

fn text_column(lang: Lang) -> usize {
    match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    }
}

/// 取一条三语文案。
pub fn text(lang: Lang, key: SecurityText) -> &'static str {
    SECURITY_TEXT
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, translations)| translations[text_column(lang)])
        .unwrap_or("")
}

/// 布尔值显示为“开启/关闭”。
pub fn on_off(lang: Lang, enabled: bool) -> &'static str {
    text(
        lang,
        if enabled {
            SecurityText::ValueOn
        } else {
            SecurityText::ValueOff
        },
    )
}

/// 布尔值显示为“是/否”。
pub fn yes_no(lang: Lang, value: bool) -> &'static str {
    text(
        lang,
        if value {
            SecurityText::Yes
        } else {
            SecurityText::No
        },
    )
}

/// 值来源的本地化标签。
pub fn source_label(lang: Lang, source: RuntimeSettingSource) -> &'static str {
    let key = match source {
        RuntimeSettingSource::Default => SecurityText::SourceDefault,
        RuntimeSettingSource::Config => SecurityText::SourceConfig,
        RuntimeSettingSource::Database => SecurityText::SourceDatabase,
    };
    text(lang, key)
}

/// 把真实的客户端错误映射成本地化标题与提示；标题附带真实 HTTP 状态码，保存失败再加前缀。
pub fn error_notice(
    lang: Lang,
    error: &SettingsError,
    action: ErrorAction,
) -> (String, &'static str) {
    use SecurityText as K;

    let (key, hint) = match error.status() {
        Some(401) => (K::ErrorUnauthorized, K::ErrorUnauthorizedHint),
        Some(403) => (K::ErrorForbidden, K::ErrorForbiddenHint),
        Some(400 | 422) => (K::ErrorBadRequest, K::ErrorBadRequestHint),
        Some(409) => (K::ErrorConflict, K::ErrorConflictHint),
        Some(503) => (K::ErrorUnavailable, K::ErrorUnavailableHint),
        Some(404 | 405) => (K::ErrorUnsupported, K::ErrorUnsupportedHint),
        Some(413) => (K::ErrorTooLarge, K::ErrorTooLargeHint),
        Some(500..=599) => (K::ErrorServer, K::ErrorServerHint),
        Some(_) => (K::ErrorUnexpected, K::ErrorUnexpectedHint),
        None => match error.kind() {
            SettingsErrorKind::Unauthenticated => (K::ErrorUnauthorized, K::ErrorUnauthorizedHint),
            SettingsErrorKind::Forbidden => (K::ErrorForbidden, K::ErrorForbiddenHint),
            SettingsErrorKind::BadRequest => (K::ErrorBadRequest, K::ErrorBadRequestHint),
            SettingsErrorKind::TooLarge => (K::ErrorTooLarge, K::ErrorTooLargeHint),
            SettingsErrorKind::Server => (K::ErrorServer, K::ErrorServerHint),
            SettingsErrorKind::Network => (K::ErrorNetwork, K::ErrorNetworkHint),
            SettingsErrorKind::InvalidResponse => (K::ErrorInvalid, K::ErrorInvalidHint),
            SettingsErrorKind::Unavailable => (K::ErrorUnsupported, K::ErrorUnsupportedHint),
            SettingsErrorKind::Unexpected => (K::ErrorUnexpected, K::ErrorUnexpectedHint),
        },
    };
    let mut title = text(lang, key).to_owned();
    if let Some(status) = error.status() {
        title.push_str(&format!(" (HTTP {status})"));
    }
    if action == ErrorAction::Save {
        title = format!("{}{}", text(lang, SecurityText::SaveFailedPrefix), title);
    }
    (title, text(lang, hint))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;
    use chiron_client::RUNTIME_SETTINGS_SCHEMA_VERSION;
    use futures_util::FutureExt as _;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn setting(
        key: &str,
        effective: Value,
        stored: Value,
        default: Value,
        source: &str,
        requires_restart: bool,
        restart_pending: bool,
        revision: u64,
    ) -> RuntimeSettingView {
        RuntimeSettingView {
            key: key.to_owned(),
            effective,
            stored,
            default,
            source: source.to_owned(),
            requires_restart,
            restart_pending,
            revision,
            updated_at: None,
        }
    }

    fn local(
        effective: bool,
        stored: bool,
        revision: u64,
        requires_restart: bool,
        restart_pending: bool,
    ) -> LocalBootstrapView {
        LocalBootstrapView {
            effective,
            stored,
            default: true,
            source: RuntimeSettingSource::Database,
            requires_restart,
            restart_pending,
            revision,
            updated_at: Some(1_700_000_000_000),
        }
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: None,
            message: None,
        }
    }

    fn error(status: u16) -> SettingsError {
        SettingsError::from_client_error(&http_error(status))
    }

    fn ready<T>(future: SettingsFuture<'_, T>) -> T {
        future
            .now_or_never()
            .expect("the local fake future resolves immediately")
    }

    /// 记录真实传给更新接口的参数并回放预置结果的数据源。
    struct FakeSource {
        loads: Mutex<VecDeque<Result<LocalBootstrapView, ClientError>>>,
        saves: Mutex<VecDeque<Result<LocalBootstrapView, ClientError>>>,
        saved_requests: Mutex<Vec<(bool, u64)>>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                loads: Mutex::new(VecDeque::new()),
                saves: Mutex::new(VecDeque::new()),
                saved_requests: Mutex::new(Vec::new()),
            }
        }

        fn push_load(mut self, result: Result<LocalBootstrapView, ClientError>) -> Self {
            self.loads.get_mut().expect("loads lock").push_back(result);
            self
        }

        fn push_save(mut self, result: Result<LocalBootstrapView, ClientError>) -> Self {
            self.saves.get_mut().expect("saves lock").push_back(result);
            self
        }

        fn saved_requests(&self) -> Vec<(bool, u64)> {
            self.saved_requests
                .lock()
                .expect("saved requests lock")
                .clone()
        }
    }

    impl LocalBootstrapSettingsSource for FakeSource {
        fn get_local_bootstrap<'a>(
            &'a self,
        ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>> {
            let result = self
                .loads
                .lock()
                .expect("loads lock")
                .pop_front()
                .expect("unexpected get_local_bootstrap call");
            Box::pin(async move { result })
        }

        fn update_local_bootstrap<'a>(
            &'a self,
            enabled: bool,
            expected_revision: u64,
        ) -> SettingsFuture<'a, Result<LocalBootstrapView, ClientError>> {
            self.saved_requests
                .lock()
                .expect("saved requests lock")
                .push((enabled, expected_revision));
            let result = self
                .saves
                .lock()
                .expect("saves lock")
                .pop_front()
                .expect("unexpected update_local_bootstrap call");
            Box::pin(async move { result })
        }
    }

    #[test]
    fn every_security_text_has_distinct_non_empty_translations() {
        for key in SecurityText::ALL {
            let row = SECURITY_TEXT
                .iter()
                .find(|(candidate, _)| candidate == key)
                .unwrap_or_else(|| panic!("missing row for {key:?}"));
            assert_eq!(row.1.len(), 3);
            for column in row.1 {
                assert!(
                    !column.trim().is_empty(),
                    "{key:?} has an empty translation"
                );
            }
            assert_ne!(row.1[0], row.1[1], "{key:?} zh/en must differ");
            assert_ne!(row.1[0], row.1[2], "{key:?} zh/ar must differ");
            assert_ne!(row.1[1], row.1[2], "{key:?} en/ar must differ");
        }
    }

    #[test]
    fn view_parses_the_real_shape_of_local_bootstrap_and_rejects_unknown_values() {
        let view = LocalBootstrapView::from_setting(&setting(
            "local_bootstrap",
            json!(true),
            json!(true),
            json!(true),
            "config",
            false,
            false,
            3,
        ))
        .expect("the real GET shape parses");
        assert!(view.effective);
        assert!(view.stored);
        assert!(view.default);
        assert_eq!(view.source, RuntimeSettingSource::Config);
        assert!(!view.requires_restart);
        assert!(!view.restart_pending);
        assert_eq!(view.revision, 3);
        assert_eq!(view.updated_at, None);
        assert!(!view.next_value());
        assert!(!view.pending_restart());

        // 只有 local_bootstrap 且三个值都是布尔、来源已知时才接受；字符串 "true" 不会被当成真。
        assert!(
            LocalBootstrapView::from_setting(&setting(
                "turn_timeout_secs",
                json!(true),
                json!(true),
                json!(true),
                "default",
                false,
                false,
                0,
            ))
            .is_none()
        );
        assert!(
            LocalBootstrapView::from_setting(&setting(
                "local_bootstrap",
                json!("true"),
                json!(true),
                json!(true),
                "default",
                false,
                false,
                0,
            ))
            .is_none()
        );
        assert!(
            LocalBootstrapView::from_setting(&setting(
                "local_bootstrap",
                json!(true),
                json!(1),
                json!(true),
                "default",
                false,
                false,
                0,
            ))
            .is_none()
        );
        assert!(
            LocalBootstrapView::from_setting(&setting(
                "local_bootstrap",
                json!(true),
                json!(true),
                json!(true),
                "environment",
                false,
                false,
                0,
            ))
            .is_none()
        );
    }

    #[test]
    fn full_settings_view_exposes_only_the_local_bootstrap_key() {
        let settings = RuntimeSettingsView {
            schema_version: RUNTIME_SETTINGS_SCHEMA_VERSION,
            settings: vec![
                setting(
                    "smtp_password",
                    json!("sensitive-value"),
                    json!("sensitive-value"),
                    json!(""),
                    "database",
                    false,
                    false,
                    9,
                ),
                setting(
                    "local_bootstrap",
                    json!(false),
                    json!(false),
                    json!(true),
                    "database",
                    false,
                    false,
                    5,
                ),
                setting(
                    "cors_origins",
                    json!(["https://example.test"]),
                    json!(["https://example.test"]),
                    json!([]),
                    "database",
                    false,
                    false,
                    2,
                ),
            ],
        };
        let view = LocalBootstrapView::from_settings(&settings).expect("local_bootstrap row");
        assert!(!view.effective);
        assert!(!view.stored);
        assert!(view.default);
        assert_eq!(view.source, RuntimeSettingSource::Database);
        assert_eq!(view.revision, 5);
        assert!(view.updated_at.is_none());

        let without_local = RuntimeSettingsView {
            schema_version: RUNTIME_SETTINGS_SCHEMA_VERSION,
            settings: vec![settings.settings[0].clone()],
        };
        assert!(LocalBootstrapView::from_settings(&without_local).is_none());
    }

    #[test]
    fn pending_restart_uses_both_the_flag_and_the_effective_stored_difference() {
        // 仅仅 requiresRestart 并不代表有待生效的差异：生效值与保存值相等时已一致。
        assert!(!local(true, true, 1, true, false).pending_restart());
        assert!(!local(false, false, 1, true, false).pending_restart());
        assert!(local(true, false, 1, true, false).pending_restart());
        assert!(local(false, true, 1, true, false).pending_restart());
        let flagged = local(true, true, 1, true, true);
        assert!(flagged.pending_restart());
        assert!(!local(true, true, 1, false, false).pending_restart());
        assert!(!local(false, false, 1, false, false).pending_restart());

        assert_eq!(
            saved_notice(&local(true, false, 2, true, true)),
            SecurityText::SavedPendingDisable
        );
        assert_eq!(
            saved_notice(&local(false, true, 2, true, true)),
            SecurityText::SavedPendingEnable
        );
        assert_eq!(
            saved_notice(&local(true, true, 2, false, false)),
            SecurityText::SavedEnabled
        );
        assert_eq!(
            saved_notice(&local(false, false, 2, false, false)),
            SecurityText::SavedDisabled
        );
        assert_eq!(
            toggle_action_notice(&local(true, false, 2, true, true)),
            SecurityText::ToggleRevertEnable
        );
        assert_eq!(
            toggle_action_notice(&local(false, true, 2, true, true)),
            SecurityText::ToggleRevertDisable
        );
        assert_eq!(
            toggle_action_notice(&local(true, true, 2, false, false)),
            SecurityText::ToggleDisable
        );
        assert_eq!(
            toggle_action_notice(&local(false, false, 2, false, false)),
            SecurityText::ToggleEnable
        );
    }

    #[test]
    fn no_source_client_stays_not_provided_and_offers_no_toggle_or_save() {
        let mut model = LocalBootstrapModel::new(false);
        assert_eq!(model.state(), &LocalBootstrapState::NotProvided);
        assert!(model.view().is_none());
        assert!(model.begin_load().is_none());
        assert!(model.request_toggle().is_none());
        assert!(model.begin_save().is_none());
        assert!(!model.can_request_change());
        assert!(!model.saved());
        assert!(model.save_error().is_none());
        assert!(!model.apply_load(1, Ok(local(false, false, 0, false, false))));
        assert_eq!(model.state(), &LocalBootstrapState::NotProvided);
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            assert!(!text(lang, SecurityText::NoSourceTitle).is_empty());
            assert!(!text(lang, SecurityText::NoSourceHint).is_empty());
        }
    }

    #[test]
    fn loading_rejects_stale_responses_and_only_accepts_the_latest_token() {
        let mut model = LocalBootstrapModel::new(true);
        assert_eq!(model.state(), &LocalBootstrapState::Loading);
        assert!(!model.can_request_change());
        let first = model.begin_load().expect("initial load starts");
        assert!(model.begin_load().is_none(), "a load is already in flight");
        let fresh = local(true, true, 1, false, false);
        assert!(!model.apply_load(first + 1, Ok(fresh.clone())));
        assert_eq!(model.state(), &LocalBootstrapState::Loading);
        assert!(model.apply_load(first, Ok(fresh.clone())));
        assert_eq!(model.state(), &LocalBootstrapState::Ready(fresh.clone()));
        assert!(model.can_request_change());

        let refresh = model.begin_load().expect("refresh starts");
        assert!(
            model.begin_load().is_none(),
            "refresh keeps one load in flight"
        );
        assert!(model.apply_load(refresh, Ok(local(false, false, 2, false, false))));
        assert_eq!(model.view(), Some(&local(false, false, 2, false, false)));
    }

    #[test]
    fn toggle_requires_explicit_confirmation_for_both_enable_and_disable() {
        // 关闭状态：切换目标是开启，必须确认后才生成带修订号的保存请求。
        let mut model = LocalBootstrapModel::new(true);
        let token = model.begin_load().unwrap();
        assert!(model.apply_load(token, Ok(local(false, false, 7, false, false))));
        assert!(
            model.begin_save().is_none(),
            "nothing can be saved before the user requests a change"
        );
        assert_eq!(model.request_toggle(), Some(true));
        assert_eq!(model.confirmation_target(), Some(true));
        assert!(!model.can_request_change());
        assert_eq!(
            model.request_toggle(),
            None,
            "confirmation is already pending"
        );
        assert!(model.cancel_confirmation());
        assert!(model.confirmation_target().is_none());
        assert!(
            model.begin_save().is_none(),
            "a cancelled confirmation cannot save"
        );
        assert_eq!(model.request_toggle(), Some(true));
        let save = model.begin_save().expect("confirmed enable");
        assert!(save.enabled);
        assert_eq!(save.expected_revision, 7);

        // 开启状态：切换目标是关闭，同样必须确认。
        let mut model = LocalBootstrapModel::new(true);
        let token = model.begin_load().unwrap();
        assert!(model.apply_load(token, Ok(local(true, true, 4, false, false))));
        assert_eq!(model.request_toggle(), Some(false));
        assert!(model.cancel_confirmation());
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().expect("confirmed disable");
        assert!(!save.enabled);
        assert_eq!(save.expected_revision, 4);
    }

    #[test]
    fn load_failures_hide_values_and_localize_the_real_http_status() {
        for status in [400, 401, 403, 503] {
            let mut model = LocalBootstrapModel::new(true);
            let token = model.begin_load().unwrap();
            let failure = error(status);
            assert!(model.apply_load(token, Err(failure.clone())));
            assert_eq!(model.state(), &LocalBootstrapState::Failed(failure.clone()));
            assert!(model.view().is_none());
            assert!(!model.can_request_change());
            assert!(model.request_toggle().is_none());
            assert!(model.begin_save().is_none());

            for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
                let (title, hint) = error_notice(lang, &failure, ErrorAction::Load);
                assert!(
                    title.contains(&status.to_string()),
                    "{title} names HTTP {status}"
                );
                assert!(!hint.is_empty());
                let (_, save_hint) = error_notice(lang, &error(status), ErrorAction::Save);
                assert!(!save_hint.is_empty());
            }
            // 失败后可以重试读取，并恢复到真实视图。
            let retry = model.begin_load().expect("retry after failure");
            assert!(model.apply_load(retry, Ok(local(false, false, 0, false, false))));
            assert!(model.view().is_some());
        }
    }

    #[test]
    fn save_uses_the_observed_revision_and_applies_the_server_response() {
        let source = FakeSource::new()
            .push_load(Ok(local(true, true, 3, false, false)))
            .push_save(Ok(local(false, false, 4, false, false)));
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        let loaded = ready(source.get_local_bootstrap()).map_err(SettingsError::from);
        assert!(model.apply_load(load, loaded));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().expect("confirmed save");
        assert_eq!((save.enabled, save.expected_revision), (false, 3));
        assert!(model.is_saving());
        assert!(!model.can_request_change());
        let result = ready(source.update_local_bootstrap(save.enabled, save.expected_revision))
            .map_err(SettingsError::from);
        assert_eq!(source.saved_requests(), vec![(false, 3)]);
        assert_eq!(
            model.apply_save(save.token, result),
            SecuritySaveFollowUp::None
        );
        assert_eq!(
            model.state(),
            &LocalBootstrapState::Ready(local(false, false, 4, false, false)),
            "the server response, not the request target, becomes the shown value"
        );
        assert!(model.saved());
        assert!(model.save_error().is_none());
        assert!(!model.is_saving());
        assert!(model.can_request_change());
    }

    #[test]
    fn a_stale_save_response_cannot_replace_a_newer_load_or_save() {
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        assert!(model.apply_load(load, Ok(local(true, true, 3, false, false))));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().unwrap();
        assert_eq!(
            model.apply_save(save.token + 1, Ok(local(false, false, 4, false, false))),
            SecuritySaveFollowUp::None
        );
        assert_eq!(model.view(), Some(&local(true, true, 3, false, false)));
        assert!(model.is_saving());
        assert!(!model.saved());
    }

    #[test]
    fn conflict_asks_for_a_refresh_and_keeps_the_prompt_across_the_refresh() {
        let source = FakeSource::new()
            .push_load(Ok(local(true, true, 3, false, false)))
            .push_save(Err(http_error(409)))
            .push_load(Ok(local(true, true, 5, false, false)));
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        let loaded = ready(source.get_local_bootstrap()).map_err(SettingsError::from);
        assert!(model.apply_load(load, loaded));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().unwrap();
        let result = ready(source.update_local_bootstrap(save.enabled, save.expected_revision))
            .map_err(SettingsError::from);
        assert_eq!(
            model.apply_save(save.token, result),
            SecuritySaveFollowUp::Refresh,
            "409 must trigger a refresh instead of pretending to save"
        );
        assert_eq!(source.saved_requests(), vec![(false, 3)]);
        assert_eq!(
            model.save_error().map(SettingsError::status),
            Some(Some(409))
        );
        assert!(!model.saved());
        assert_eq!(
            model.view(),
            Some(&local(true, true, 3, false, false)),
            "the unaccepted local value is never shown"
        );

        // 页面收到 Refresh 后先 begin_refresh：读取期间保留冲突提示并隐藏旧值。
        let refresh = model.begin_refresh().expect("409 refresh starts");
        assert_eq!(model.state(), &LocalBootstrapState::Loading);
        assert_eq!(
            model.save_error().map(SettingsError::status),
            Some(Some(409))
        );
        let refreshed = ready(source.get_local_bootstrap()).map_err(SettingsError::from);
        assert!(model.apply_load(refresh, refreshed));
        assert_eq!(
            model.view(),
            Some(&local(true, true, 5, false, false)),
            "the refreshed server value is shown"
        );
        assert_eq!(
            model.save_error().map(SettingsError::status),
            Some(Some(409)),
            "the conflict prompt survives the automatic refresh"
        );
        assert!(
            !model.saved(),
            "a conflict refresh is not a successful save"
        );
        // New revision is used by the retried save: no stale expectedRevision is resent.
        assert_eq!(model.request_toggle(), Some(false));
        let retried = model.begin_save().unwrap();
        assert_eq!(retried.expected_revision, 5);

        // 手动刷新会清除旧提示。
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        assert!(model.apply_load(load, Ok(local(true, true, 1, false, false))));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().unwrap();
        assert_eq!(
            model.apply_save(save.token, Err(error(409))),
            SecuritySaveFollowUp::Refresh
        );
        assert!(model.begin_load().is_some());
        assert!(model.save_error().is_none());
    }

    #[test]
    fn save_permission_and_service_failures_are_reported_with_localized_statuses() {
        for (status, remains_editable) in [(401, false), (403, false), (400, true), (503, true)] {
            let mut model = LocalBootstrapModel::new(true);
            let load = model.begin_load().unwrap();
            assert!(model.apply_load(load, Ok(local(true, true, 6, false, false))));
            assert_eq!(model.request_toggle(), Some(false));
            let save = model.begin_save().unwrap();
            assert_eq!(
                model.apply_save(save.token, Err(error(status))),
                SecuritySaveFollowUp::None
            );
            assert_eq!(
                model.save_error().map(SettingsError::status),
                Some(Some(status))
            );
            assert!(!model.saved());
            assert_eq!(model.view(), Some(&local(true, true, 6, false, false)));
            assert_eq!(model.can_request_change(), remains_editable);
            if !remains_editable {
                assert!(model.request_toggle().is_none());
            }
            for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
                let (title, hint) =
                    error_notice(lang, model.save_error().unwrap(), ErrorAction::Save);
                assert!(
                    title.contains(&status.to_string()),
                    "{title} names HTTP {status}"
                );
                assert!(title.contains(text(lang, SecurityText::SaveFailedPrefix).trim()));
                assert!(!hint.is_empty());
            }
        }

        // 401/403 之后，手动刷新读取成功会恢复可编辑状态（权限可能已经变化）。
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        assert!(model.apply_load(load, Ok(local(true, true, 6, false, false))));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().unwrap();
        assert_eq!(
            model.apply_save(save.token, Err(error(403))),
            SecuritySaveFollowUp::None
        );
        assert!(!model.can_request_change());
        let refresh = model.begin_load().expect("manual refresh after 403");
        assert!(model.apply_load(refresh, Ok(local(true, true, 7, false, false))));
        assert!(model.can_request_change());
    }

    #[test]
    fn a_saved_change_that_needs_a_restart_is_never_reported_as_effective() {
        let mut model = LocalBootstrapModel::new(true);
        let load = model.begin_load().unwrap();
        assert!(model.apply_load(load, Ok(local(true, true, 2, true, false))));
        assert_eq!(model.request_toggle(), Some(false));
        let save = model.begin_save().unwrap();
        assert_eq!(save.expected_revision, 2);
        // 服务端：已保存为关闭，但当前仍生效；需要重启。
        let pending = LocalBootstrapView {
            effective: true,
            stored: false,
            default: true,
            source: RuntimeSettingSource::Database,
            requires_restart: true,
            restart_pending: true,
            revision: 3,
            updated_at: Some(1_700_000_000_000),
        };
        assert_eq!(
            model.apply_save(save.token, Ok(pending.clone())),
            SecuritySaveFollowUp::None
        );
        assert_eq!(model.view(), Some(&pending));
        assert!(model.saved());
        assert!(pending.pending_restart());
        assert!(pending.effective, "effective is still the old value");
        assert!(!pending.stored);
        assert_eq!(saved_notice(&pending), SecurityText::SavedPendingDisable);
        assert_eq!(
            text(Lang::ZhCn, saved_notice(&pending)),
            "已保存，但尚未生效：需要重启后才会关闭本地免密登录，当前仍然允许。"
        );
        let (_, hint) = error_notice(Lang::EnUs, &error(503), ErrorAction::Save);
        assert!(!hint.is_empty());
    }

    #[test]
    fn missing_and_forbidden_reads_render_localized_permission_errors_in_all_languages() {
        let cases = [
            (
                error(403),
                ["权限不足", "Permission denied", "صلاحيات غير كافية"],
            ),
            (
                error(401),
                ["需要登录", "Sign-in required", "يلزم تسجيل الدخول"],
            ),
            (
                error(503),
                [
                    "服务暂时不可用",
                    "Service unavailable",
                    "الخدمة غير متاحة مؤقتًا",
                ],
            ),
            (
                error(400),
                ["请求被拒绝", "Request rejected", "تم رفض الطلب"],
            ),
        ];
        for (failure, expected_titles) in cases {
            for (lang, expected) in [Lang::ZhCn, Lang::EnUs, Lang::Ar]
                .into_iter()
                .zip(expected_titles)
            {
                let (title, hint) = error_notice(lang, &failure, ErrorAction::Load);
                assert!(
                    title.starts_with(expected),
                    "{title} should start with {expected}"
                );
                assert!(!hint.is_empty());
                assert_eq!(hint, error_notice(lang, &failure, ErrorAction::Load).1);
            }
        }
        // 普通用户/API key 的 403 提示明确说明只有管理员或 owner 会话可读写。
        let (_, zh_hint) = error_notice(Lang::ZhCn, &error(403), ErrorAction::Load);
        assert!(zh_hint.contains("管理员"));
        assert!(zh_hint.contains("API key"));
        let (_, en_hint) = error_notice(Lang::EnUs, &error(403), ErrorAction::Save);
        assert!(en_hint.contains("administrator or owner"));
        assert!(en_hint.contains("API keys"));
    }

    #[test]
    fn unsupported_network_and_invalid_responses_do_not_invent_a_value() {
        let unsupported =
            SettingsError::from_client_error(&ClientError::Unsupported("nope".to_owned()));
        let (title, hint) = error_notice(Lang::EnUs, &unsupported, ErrorAction::Load);
        assert_eq!(
            title,
            "Runtime settings are not supported by this client or server"
        );
        assert!(!hint.is_empty());
        let network = SettingsError::from_client_error(&ClientError::Transport {
            kind: chiron_client::TransportErrorKind::Timeout,
            message: "timed out".to_owned(),
        });
        let (title, _) = error_notice(Lang::ZhCn, &network, ErrorAction::Save);
        assert!(title.starts_with("保存失败："));
        assert!(
            !title.contains("timed out"),
            "raw transport detail is not shown"
        );
        let invalid =
            SettingsError::from_client_error(&ClientError::InvalidResponse("bad".to_owned()));
        let (title, _) = error_notice(Lang::ZhCn, &invalid, ErrorAction::Load);
        assert!(title.contains("无法识别"));

        for status in [404, 405] {
            let (title, hint) = error_notice(Lang::EnUs, &error(status), ErrorAction::Load);
            assert!(title.contains("not supported"));
            assert!(title.contains(&status.to_string()));
            assert!(!hint.is_empty());
        }
        let (title, _) = error_notice(Lang::EnUs, &error(500), ErrorAction::Load);
        assert!(title.contains("Server error"));
        assert!(title.contains("500"));
    }

    #[test]
    fn enable_and_disable_warnings_are_distinct_and_cover_the_risks_in_every_language() {
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            for (title, body) in [
                (
                    SecurityText::ConfirmEnableTitle,
                    SecurityText::ConfirmEnableBody,
                ),
                (
                    SecurityText::ConfirmDisableTitle,
                    SecurityText::ConfirmDisableBody,
                ),
            ] {
                assert!(!text(lang, title).is_empty());
                assert!(!text(lang, body).is_empty());
            }
            assert_ne!(
                text(lang, SecurityText::ConfirmEnableBody),
                text(lang, SecurityText::ConfirmDisableBody)
            );
            assert!(!text(lang, SecurityText::RiskEnabled).is_empty());
            assert!(!text(lang, SecurityText::RiskDisabled).is_empty());
            assert!(!text(lang, SecurityText::RiskRemote).is_empty());
            assert!(!text(lang, SecurityText::ToggleEnable).is_empty());
            assert!(!text(lang, SecurityText::ToggleDisable).is_empty());
            assert_eq!(on_off(lang, true), text(lang, SecurityText::ValueOn));
            assert_eq!(on_off(lang, false), text(lang, SecurityText::ValueOff));
            assert_eq!(yes_no(lang, true), text(lang, SecurityText::Yes));
            assert_eq!(yes_no(lang, false), text(lang, SecurityText::No));
        }
        assert!(text(Lang::ZhCn, SecurityText::RiskEnabled).contains("同一系统用户"));
        assert!(text(Lang::ZhCn, SecurityText::RiskEnabled).contains("无需密码"));
        assert!(text(Lang::ZhCn, SecurityText::RiskDisabled).contains("密码"));
        assert!(text(Lang::ZhCn, SecurityText::RiskRemote).contains("远程"));
        assert!(text(Lang::EnUs, SecurityText::RiskEnabled).contains("same system user"));
        assert!(text(Lang::EnUs, SecurityText::RiskDisabled).contains("password"));
        assert!(text(Lang::EnUs, SecurityText::RiskRemote).contains("Remote origins"));
        assert_eq!(
            source_label(Lang::ZhCn, RuntimeSettingSource::Default),
            "默认值"
        );
        assert_eq!(
            source_label(Lang::EnUs, RuntimeSettingSource::Database),
            "Database (runtime override)"
        );
    }

    #[test]
    fn timestamps_are_rendered_as_utc_or_absent() {
        assert_eq!(format_updated_at(None), None);
        assert_eq!(
            format_updated_at(Some(0)).as_deref(),
            Some("1970-01-01 00:00:00 UTC")
        );
        assert_eq!(
            format_updated_at(Some(1_700_000_000_000)).as_deref(),
            Some("2023-11-14 22:13:20 UTC")
        );
        assert_eq!(
            format_updated_at(Some(1_700_000_000_123)).as_deref(),
            Some("2023-11-14 22:13:20 UTC"),
            "sub-second precision is dropped, never rounded into a future second"
        );
    }
}
