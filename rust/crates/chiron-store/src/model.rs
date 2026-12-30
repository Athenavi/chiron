//! 数据模型与写入型入参。
//!
//! Rust 侧字段一律 `snake_case`，`serde` 序列化为 `camelCase` 以对齐旧 HTTP/IPC API。

use serde::{Deserialize, Serialize};

/// 新建用户未指定角色时使用的默认角色。
pub const DEFAULT_USER_ROLE: &str = "member";
/// 新建用户未指定租户时使用的默认租户 id。
pub const DEFAULT_USER_TENANT_ID: i64 = 1;

/// 会话归属范围：属主用户 id + 租户 id。
///
/// 作用域 API 只读写同时匹配两者且归属明确的会话；迁移前没有归属的旧会话不会被任何
/// 作用域看到（fail-closed），只能通过未作用域的旧 API 读取或迁移。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionScope {
    owner_id: String,
    tenant_id: i64,
}

impl SessionScope {
    /// 构造归属范围。属主 id 不得为空白、租户 id 必须为正，仓储调用时会校验。
    pub fn new(owner_id: impl Into<String>, tenant_id: i64) -> Self {
        Self {
            owner_id: owner_id.into(),
            tenant_id,
        }
    }

    /// 属主用户 id。
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    /// 租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }
}

/// 支持的主题取值（与 `chiron-ui` 的 `ThemeName` 序列化值一致）。
pub const AVAILABLE_THEMES: [&str; 2] = ["chiron-light", "chiron-dark"];
/// 默认主题（与桌面 / Web 启动默认 `ThemeName::ChironDark` 一致）。
pub const DEFAULT_THEME: &str = "chiron-dark";
/// 支持的语言取值（与 `chiron-ui` 的 `Lang` 序列化值一致）。
pub const AVAILABLE_LANGUAGES: [&str; 3] = ["zh-CN", "en-US", "ar"];
/// 默认语言（与桌面 / Web 启动默认 `Lang::ZhCn` 一致）。
pub const DEFAULT_LANGUAGE: &str = "zh-CN";
/// 单条偏好 JSON 文档的字节上限（schema v5 的 CHECK 使用同一上限）。
pub const PREFERENCES_MAX_BYTES: usize = 1024;

/// 用户偏好的作用域：用户 id + 租户 id。
///
/// 偏好表以 `(tenant_id, user_id)` 为复合主键，两个都匹配才可读写；同一用户 id 在不同
/// 租户下是两条独立记录。用户 id 不得为空白、租户 id 必须为正，仓储调用时会校验。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferenceScope {
    user_id: String,
    tenant_id: i64,
}

impl PreferenceScope {
    /// 构造偏好作用域。用户 id 不得为空白、租户 id 必须为正，仓储调用时会校验。
    pub fn new(user_id: impl Into<String>, tenant_id: i64) -> Self {
        Self {
            user_id: user_id.into(),
            tenant_id,
        }
    }

    /// 用户 id。
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// 租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }
}

/// 按用户 / 租户持久化的 UI 偏好。
///
/// 当前只包含主题与语言；未知字段在反序列化时被拒绝（`deny_unknown_fields`），避免把
/// 偏好表当作任意 JSON 存储。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserPreferences {
    /// 主题（[`AVAILABLE_THEMES`] 之一）。
    pub theme: String,
    /// 语言（[`AVAILABLE_LANGUAGES`] 之一）。
    pub language: String,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_owned(),
            language: DEFAULT_LANGUAGE.to_owned(),
        }
    }
}

impl UserPreferences {
    /// 以主题与语言构造偏好；取值在写入前由 [`UserPreferences::validate`] 校验。
    pub fn new(theme: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            theme: theme.into(),
            language: language.into(),
        }
    }

    /// 校验主题与语言是否为受支持的取值；未知值返回 [`crate::StoreError::InvalidInput`]。
    pub fn validate(&self) -> crate::StoreResult<()> {
        if !AVAILABLE_THEMES.contains(&self.theme.as_str()) {
            return Err(crate::StoreError::InvalidInput(
                "unsupported theme preference".to_owned(),
            ));
        }
        if !AVAILABLE_LANGUAGES.contains(&self.language.as_str()) {
            return Err(crate::StoreError::InvalidInput(
                "unsupported language preference".to_owned(),
            ));
        }
        Ok(())
    }
}

/// 读取 / 保存偏好后的记录：当前取值 + 最近写入时间。
///
/// `updated_at` 为 `None` 表示该作用域尚未保存过偏好，`preferences` 是默认值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferencesRecord {
    /// 当前偏好（没有记录时为默认值）。
    pub preferences: UserPreferences,
    /// 最近写入时间（Unix 毫秒）；没有记录时为 `None`。
    pub updated_at: Option<i64>,
}

/// 通知列表单页的最大条数（仓储与网关共用同一上限）。
pub const NOTIFICATION_PAGE_MAX_LIMIT: u32 = 100;
/// 通知 `detail` 的最大字符数（schema v6 的 CHECK 使用同一上限）。
pub const NOTIFICATION_DETAIL_MAX_CHARS: usize = 500;

/// 通知作用域：用户 id + 租户 id。
///
/// 通知表以 `(tenant_id, user_id)` 归属，列表、未读数与已读操作都同时匹配两者；
/// 用户 id 不得为空白、租户 id 必须为正，仓储调用时会校验（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationScope {
    user_id: String,
    tenant_id: i64,
}

impl NotificationScope {
    /// 构造通知作用域。用户 id 不得为空白、租户 id 必须为正，仓储调用时会校验。
    pub fn new(user_id: impl Into<String>, tenant_id: i64) -> Self {
        Self {
            user_id: user_id.into(),
            tenant_id,
        }
    }

    /// 用户 id。
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// 租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }
}

/// 系统通知的类型。只包含由真实系统事件产生的两种回合失败通知。
///
/// 数据库的 `kind` CHECK 同样只允许这两个值；不存在支付、套餐、演示或客户端自定义类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    /// 回合进入 `failed` 终态（例如 Provider、运行时或持久化失败）。
    TurnFailed,
    /// 启动恢复把进程遗留的 `running` 回合标记为 `failed`（回合被中断）。
    TurnInterrupted,
}

impl NotificationKind {
    /// 全部受支持的通知类型。
    pub const ALL: [Self; 2] = [Self::TurnFailed, Self::TurnInterrupted];

    /// 数据库中存储、并出现在 HTTP 响应里的文本值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TurnFailed => "turn_failed",
            Self::TurnInterrupted => "turn_interrupted",
        }
    }

    /// 从文本解析；未知取值返回 `None`（读取时按损坏数据 fail-closed）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "turn_failed" => Some(Self::TurnFailed),
            "turn_interrupted" => Some(Self::TurnInterrupted),
            _ => None,
        }
    }

    /// 为某个回合构造幂等键：同一回合的同一类型只会存在一条通知。
    pub fn dedupe_key(self, turn_id: &str) -> String {
        format!("{}:{turn_id}", self.as_str())
    }
}

/// 一条按用户 / 租户隔离的系统通知。
///
/// `session_id` / `turn_id` 始终指向真实的会话与回合；会话或回合被删除时通知随之级联删除。
/// `read_at` 为 `None` 表示未读。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationRecord {
    /// 通知 id。
    pub id: String,
    /// 通知类型。
    pub kind: NotificationKind,
    /// 触发通知的会话 id。
    pub session_id: String,
    /// 触发通知的回合 id。
    pub turn_id: String,
    /// 失败 / 中断原因（已截断到 [`NOTIFICATION_DETAIL_MAX_CHARS`] 个字符）。
    #[serde(default)]
    pub detail: Option<String>,
    /// 首次标记已读的时间（Unix 毫秒）；未读为 `None`。
    #[serde(default)]
    pub read_at: Option<i64>,
    /// 通知产生时间（Unix 毫秒）。
    pub created_at: i64,
}

impl NotificationRecord {
    /// 是否未读。
    pub fn is_unread(&self) -> bool {
        self.read_at.is_none()
    }
}

/// 通知分页结果：当前页条目、匹配 `unread_only` 的总数、全部未读数与分页参数。
///
/// `unread` 始终是该作用域的全部未读数（不受 `unread_only` 过滤影响），可直接用于未读徽标；
/// `total` 是匹配当前过滤条件的总数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPage {
    /// 当前页的通知，按 `created_at` 降序（同毫秒按 id 降序）。
    pub items: Vec<NotificationRecord>,
    /// 匹配过滤条件的通知总数。
    pub total: u64,
    /// 该作用域的全部未读数。
    pub unread: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

/// 标记单条通知已读后的结果：命中的通知（不存在或不属于当前作用域时为 `None`）与最新未读数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationReadState {
    /// 命中并（必要时）标记为已读的通知；`None` 表示通知不存在或不属于该作用域。
    pub notification: Option<NotificationRecord>,
    /// 操作后该作用域的全部未读数。
    pub unread: u64,
}

/// 全部标记已读的结果：本次新标记的条数、操作后的未读数与使用的已读时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationReadSummary {
    /// 本次从 `read_at IS NULL` 变为已读的条数（已读的不重复计数）。
    pub updated: u64,
    /// 操作后的未读数。
    pub unread: u64,
    /// 写入的 `read_at`（Unix 毫秒，与 `created_at` 同一时钟）。
    pub read_at: i64,
}

/// 删除 / 清空通知后的结果：本次实际删除的条数与作用域内最新的未读数、总数。
///
/// 三个字段都在同一个写事务里读取：`deleted` 是本次 `DELETE` 影响的条数；`unread` / `total`
/// 是删除后该 `(tenant_id, user_id)` 的真实剩余数量，可直接用于未读徽标与列表计数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationDeleteSummary {
    /// 本次实际删除的通知条数（单条删除为 1；清空时可为 0）。
    pub deleted: u64,
    /// 删除后该作用域的全部未读数。
    pub unread: u64,
    /// 删除后该作用域的全部通知总数。
    pub total: u64,
}

/// 会话元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// 会话 id。
    pub id: String,
    /// 会话标题。
    pub title: String,
    /// 最近使用的模型名（可空）。
    pub model: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
    /// 是否已归档。
    pub archived: bool,
    /// 属主用户 id；v4 迁移前没有归属的旧会话为 `None`。
    pub owner_id: Option<String>,
    /// 租户 id；v4 迁移前没有归属的旧会话为 `None`。
    pub tenant_id: Option<i64>,
}

/// [`crate::SqliteStore::create_session`] 的输入。
///
/// 新建会话必须给出明确归属，没有默认归属，避免静默写入无人负责/跨用户的命名空间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSession {
    /// 归属范围（属主用户 id + 租户 id）。
    pub scope: SessionScope,
    /// 指定 id；`None` 时由 [`crate::new_id`] 生成。
    pub id: Option<String>,
    /// 会话标题。
    pub title: String,
    /// 模型名。
    pub model: Option<String>,
}

impl NewSession {
    /// 以归属范围与标题创建输入。
    pub fn new(scope: SessionScope, title: impl Into<String>) -> Self {
        Self {
            scope,
            id: None,
            title: title.into(),
            model: None,
        }
    }

    /// 指定会话 id（由调用方掌控 id 时使用）。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 指定模型名。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// 会话内的一条消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// 消息 id。
    pub id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 会话内递增序号（从 1 开始）。
    pub seq: i64,
    /// 角色（`user` / `assistant` / `system` / `tool` 等）。
    pub role: String,
    /// 消息正文。
    pub content: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 附加元数据（JSON 文本，可空）。
    pub metadata: Option<String>,
}

/// [`crate::SqliteStore::append_message_for`] 的输入。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMessage {
    /// 指定 id；`None` 时由 [`crate::new_id`] 生成。
    pub id: Option<String>,
    /// 角色。
    pub role: String,
    /// 消息正文。
    pub content: String,
    /// 附加元数据（JSON 文本）。
    pub metadata: Option<String>,
}

impl NewMessage {
    /// 以角色与正文创建输入。
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: None,
            role: role.into(),
            content: content.into(),
            metadata: None,
        }
    }

    /// 指定消息 id。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 附带 JSON 元数据文本。
    pub fn with_metadata(mut self, metadata: impl Into<String>) -> Self {
        self.metadata = Some(metadata.into());
        self
    }
}

/// 回合（一次 agent 运行）的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    /// 运行中。
    Running,
    /// 正常结束。
    Completed,
    /// 失败结束（见 `Turn::error`）。
    Failed,
    /// 被取消。
    Cancelled,
}

impl TurnStatus {
    /// 数据库中存储的文本值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 从数据库文本解析；未知取值返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// 是否为终态（非 `running`）。
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// 一个回合记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    /// 回合 id。
    pub id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 回合状态。
    pub status: TurnStatus,
    /// 开始时间（Unix 毫秒）。
    pub started_at: i64,
    /// 结束时间（Unix 毫秒）；运行中为 `None`。
    pub finished_at: Option<i64>,
    /// 失败原因（`failed` 时通常非空）。
    pub error: Option<String>,
    /// 使用的模型名。
    pub model: Option<String>,
    /// 输入 token 数。
    pub input_tokens: Option<i64>,
    /// 输出 token 数。
    pub output_tokens: Option<i64>,
}

/// [`crate::SqliteStore::create_turn_for`] 的输入。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTurn {
    /// 指定 id；`None` 时由 [`crate::new_id`] 生成。
    pub id: Option<String>,
    /// 使用的模型名。
    pub model: Option<String>,
}

impl NewTurn {
    /// 创建默认输入。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定回合 id。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 指定模型名。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// [`crate::SqliteStore::finish_turn_for`] 的输入：终态、错误与 token 用量。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnOutcome {
    /// 终态（必须为 `completed` / `failed` / `cancelled`）。
    pub status: TurnStatus,
    /// 失败原因。
    pub error: Option<String>,
    /// 输入 token 数。
    pub input_tokens: Option<i64>,
    /// 输出 token 数。
    pub output_tokens: Option<i64>,
}

impl TurnOutcome {
    fn terminal(status: TurnStatus) -> Self {
        Self {
            status,
            error: None,
            input_tokens: None,
            output_tokens: None,
        }
    }

    /// 正常结束。
    pub fn completed() -> Self {
        Self::terminal(TurnStatus::Completed)
    }

    /// 失败结束，附带错误信息。
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::terminal(TurnStatus::Failed)
        }
    }

    /// 被取消。
    pub fn cancelled() -> Self {
        Self::terminal(TurnStatus::Cancelled)
    }

    /// 记录 token 用量。
    pub fn with_tokens(mut self, input_tokens: i64, output_tokens: i64) -> Self {
        self.input_tokens = Some(input_tokens);
        self.output_tokens = Some(output_tokens);
        self
    }
}

/// 用量查询的时间范围（Unix 毫秒）：`from` 闭、`to` 开。
///
/// 两个边界都可选：`from = None` 表示不设下界，`to = None` 表示不设上界。实际过滤列是
/// `turns.started_at`，即 `from <= started_at < to`。仓储与网关都拒绝负值以及 `from > to`
/// 的反向范围；`from == to` 是合法的空区间，返回全 0 与空数组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageQuery {
    /// 下界（含），Unix 毫秒。
    #[serde(default)]
    pub from: Option<i64>,
    /// 上界（不含），Unix 毫秒。
    #[serde(default)]
    pub to: Option<i64>,
}

impl UsageQuery {
    /// 无界的用量查询。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置闭的下界（Unix 毫秒）。
    pub fn from_ms(mut self, from: i64) -> Self {
        self.from = Some(from);
        self
    }

    /// 设置开的上界（Unix 毫秒）。
    pub fn to_ms(mut self, to: i64) -> Self {
        self.to = Some(to);
        self
    }

    /// 边界是否合法：任一给定边界必须非负，且同时存在时 `from <= to`。
    pub fn is_valid(&self) -> bool {
        self.from.is_none_or(|from| from >= 0)
            && self.to.is_none_or(|to| to >= 0)
            && match (self.from, self.to) {
                (Some(from), Some(to)) => from <= to,
                _ => true,
            }
    }
}

/// 一段用量聚合的计数；只统计数据库里真实存在的值，绝不估算缺失 token。
///
/// - `turns`：区间内的回合数（包含 `running` / `failed` / `cancelled` 等所有状态）；
/// - `input_tokens` / `output_tokens`：所有非空 token 值的和；
/// - `turns_missing_tokens`：`input_tokens` 或 `output_tokens` 至少一个为 `NULL` 的回合数。
///
/// 因此 `turns_missing_tokens > 0` 时 token 合计只是已知值之和，调用方不得把它当作完整
/// 账单或据此推算成本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    /// 回合数。
    #[serde(default)]
    pub turns: u64,
    /// 输入 token 合计。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token 合计。
    #[serde(default)]
    pub output_tokens: u64,
    /// token 数据不完整的回合数（任一 token 列为 `NULL`）。
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// 按 UTC 日期分桶的用量；`date` 为 `YYYY-MM-DD`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageDay {
    /// UTC 日期（`YYYY-MM-DD`）。
    pub date: String,
    /// 该日回合数。
    #[serde(default)]
    pub turns: u64,
    /// 该日输入 token 合计。
    #[serde(default)]
    pub input_tokens: u64,
    /// 该日输出 token 合计。
    #[serde(default)]
    pub output_tokens: u64,
    /// 该日 token 数据不完整的回合数。
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// 按回合状态分桶的用量；只包含 `turns.status` 的真实取值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageStatusBucket {
    /// 回合状态（`running` / `completed` / `failed` / `cancelled`）。
    pub status: String,
    /// 该状态的回合数。
    #[serde(default)]
    pub turns: u64,
    /// 该状态的输入 token 合计。
    #[serde(default)]
    pub input_tokens: u64,
    /// 该状态的输出 token 合计。
    #[serde(default)]
    pub output_tokens: u64,
    /// 该状态中 token 数据不完整的回合数。
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// 按回合模型分桶的用量；模型未记录时 `model` 为 `None`（JSON `null`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageModelBucket {
    /// `turns.model` 的真实值，可能为 `None`。
    pub model: Option<String>,
    /// 该模型的回合数。
    #[serde(default)]
    pub turns: u64,
    /// 该模型的输入 token 合计。
    #[serde(default)]
    pub input_tokens: u64,
    /// 该模型的输出 token 合计。
    #[serde(default)]
    pub output_tokens: u64,
    /// 该模型中 token 数据不完整的回合数。
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// 一个归属范围（属主 + 租户）在指定时间区间内的真实 token 用量。
///
/// 只聚合 `turns` 表里已有的 `input_tokens` / `output_tokens` 值；不做任何估算或补齐，
/// 也不含价格、成本、币种或预算。`from` / `to` 原样回显请求边界（`None` 表示未设界）。
/// `days` 按日期升序，`by_status` / `by_model` 按状态 / 模型文本升序且 `null` 模型排在最后。
/// 没有数据时 `total` 全为 0、各数组为空，而不是错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    /// 查询下界（含），Unix 毫秒。
    #[serde(default)]
    pub from: Option<i64>,
    /// 查询上界（不含），Unix 毫秒。
    #[serde(default)]
    pub to: Option<i64>,
    /// 区间内总量。
    #[serde(default)]
    pub total: UsageTotals,
    /// 按 UTC 日期分桶，日期升序。
    #[serde(default)]
    pub days: Vec<UsageDay>,
    /// 按回合状态分桶，状态名升序。
    #[serde(default)]
    pub by_status: Vec<UsageStatusBucket>,
    /// 按回合模型分桶，模型名升序且 `null` 最后。
    #[serde(default)]
    pub by_model: Vec<UsageModelBucket>,
}

/// 一条持久化的运行事件（SSE 7 族的落库形态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    /// 自增事件 id，用作游标。
    pub id: i64,
    /// 所属会话 id。
    pub session_id: String,
    /// 所属回合 id（可空）。
    pub turn_id: Option<String>,
    /// 事件类型（`run_event` 等）。
    pub kind: String,
    /// 事件负载（JSON 文本）。
    pub payload: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

/// [`crate::SqliteStore::append_event_for`] 的输入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewEvent {
    /// 所属会话 id。
    pub session_id: String,
    /// 所属回合 id。
    pub turn_id: Option<String>,
    /// 事件类型。
    pub kind: String,
    /// 事件负载，落库前序列化为 JSON 文本。
    pub payload: serde_json::Value,
}

impl NewEvent {
    /// 以会话、类型与负载创建输入。
    pub fn new(
        session_id: impl Into<String>,
        kind: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id: None,
            kind: kind.into(),
            payload,
        }
    }

    /// 关联到某个回合。
    pub fn with_turn_id(mut self, turn_id: impl Into<String>) -> Self {
        self.turn_id = Some(turn_id.into());
        self
    }
}

/// 本地账号记录。
///
/// `password_hash` 是不透明口令哈希字符串：由调用方用具体口令算法生成与校验，store 只负责存取，
/// 不解析格式。`email` 与 `username` 在写入时已 trim 并转为小写，可能为空串（不会同时为空）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// 用户 id。
    pub id: String,
    /// 规范化后的邮箱（小写；可为空串）。
    pub email: String,
    /// 规范化后的用户名（小写；可为空串）。
    pub username: String,
    /// 显示名（写入时 trim；空值回落到邮箱，邮箱为空时回落到用户名）。
    pub name: String,
    /// 昵称（写入时 trim；空值回落到显示名）。
    pub nickname: String,
    /// 角色（`owner` / `admin` / `member` 等；空值回落 [`DEFAULT_USER_ROLE`]）。
    pub role: String,
    /// 租户 id（默认 [`DEFAULT_USER_TENANT_ID`]）。
    pub tenant_id: i64,
    /// 下次登录是否必须先修改口令。
    pub must_change_password: bool,
    /// 不透明口令哈希；`None` 表示该账号不可用口令登录。
    pub password_hash: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl User {
    /// 是否已设置口令（由 [`User::password_hash`] 是否存在推导，不单独落库）。
    pub fn password_set(&self) -> bool {
        self.password_hash.is_some()
    }
}

/// [`crate::SqliteStore::create_user`] 的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUser {
    /// 指定 id；`None` 时由 [`crate::new_id`] 生成。
    pub id: Option<String>,
    /// 邮箱；写入前 trim 并转小写。
    pub email: String,
    /// 用户名；写入前 trim 并转小写。
    pub username: String,
    /// 显示名；空值回落到邮箱，邮箱为空时回落到用户名。
    pub name: String,
    /// 昵称；空值回落到显示名。
    pub nickname: String,
    /// 角色；空值回落到 [`DEFAULT_USER_ROLE`]。
    pub role: String,
    /// 租户 id，必须大于 0。
    pub tenant_id: i64,
    /// 下次登录是否必须先修改口令。
    pub must_change_password: bool,
    /// 不透明口令哈希；`None` 表示不可口令登录，`Some` 时不能为空白串。
    pub password_hash: Option<String>,
}

impl Default for NewUser {
    fn default() -> Self {
        Self {
            id: None,
            email: String::new(),
            username: String::new(),
            name: String::new(),
            nickname: String::new(),
            role: DEFAULT_USER_ROLE.to_owned(),
            tenant_id: DEFAULT_USER_TENANT_ID,
            must_change_password: false,
            password_hash: None,
        }
    }
}

impl NewUser {
    /// 以邮箱与用户名创建输入；两者 trim 后至少一个非空，否则创建时返回
    /// [`crate::StoreError::InvalidInput`]。
    pub fn new(email: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            email: email.into(),
            username: username.into(),
            ..Self::default()
        }
    }

    /// 指定用户 id。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 设置显示名。
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// 设置昵称。
    pub fn with_nickname(mut self, nickname: impl Into<String>) -> Self {
        self.nickname = nickname.into();
        self
    }

    /// 设置角色。
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = role.into();
        self
    }

    /// 设置租户 id。
    pub fn with_tenant_id(mut self, tenant_id: i64) -> Self {
        self.tenant_id = tenant_id;
        self
    }

    /// 设置下次登录是否必须先修改口令。
    pub fn with_must_change_password(mut self, must_change_password: bool) -> Self {
        self.must_change_password = must_change_password;
        self
    }

    /// 设置不透明口令哈希。
    pub fn with_password_hash(mut self, password_hash: impl Into<String>) -> Self {
        self.password_hash = Some(password_hash.into());
        self
    }
}

/// [`crate::SqliteStore::update_user`] 的输入：`None` 字段保持原值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserUpdate {
    /// 新邮箱；会重新规范化，`Some("")` 表示清除邮箱。
    pub email: Option<String>,
    /// 新用户名；会重新规范化，`Some("")` 表示清除用户名。
    pub username: Option<String>,
    /// 新显示名；`None` 保持原值，`Some("")` 回落到（更新后的）邮箱或用户名。
    pub name: Option<String>,
    /// 新昵称；`None` 保持原值，`Some("")` 回落到（更新后的）显示名。
    pub nickname: Option<String>,
    /// 新角色；`None` 保持原值，空串回落到 [`DEFAULT_USER_ROLE`]。
    pub role: Option<String>,
    /// 新租户 id，必须大于 0。
    pub tenant_id: Option<i64>,
    /// 下次登录是否必须先修改口令；`None` 保持原值。
    pub must_change_password: Option<bool>,
    /// 新口令哈希：外层 `None` 保持原值，`Some(None)` 清除口令（账号改为不可口令登录），
    /// `Some(Some(hash))` 写入新的不透明哈希。
    pub password_hash: Option<Option<String>>,
}

impl UserUpdate {
    /// 空更新（不修改任何字段）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 更新邮箱（`""` 表示清除）。
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// 更新用户名（`""` 表示清除）。
    pub fn with_username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self
    }

    /// 更新显示名（`""` 回落到邮箱或用户名）。
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// 更新昵称（`""` 回落到显示名）。
    pub fn with_nickname(mut self, nickname: impl Into<String>) -> Self {
        self.nickname = Some(nickname.into());
        self
    }

    /// 更新角色（空串回落到 [`DEFAULT_USER_ROLE`]）。
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    /// 更新租户 id。
    pub fn with_tenant_id(mut self, tenant_id: i64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    /// 更新“下次登录是否必须先修改口令”。
    pub fn with_must_change_password(mut self, must_change_password: bool) -> Self {
        self.must_change_password = Some(must_change_password);
        self
    }

    /// 写入新的不透明口令哈希。
    pub fn with_password_hash(mut self, password_hash: impl Into<String>) -> Self {
        self.password_hash = Some(Some(password_hash.into()));
        self
    }

    /// 清除口令哈希（账号改为不可口令登录）。
    pub fn clear_password_hash(mut self) -> Self {
        self.password_hash = Some(None);
        self
    }
}

/// 认证令牌摘要记录：只保存令牌哈希，明文令牌不落库。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthToken {
    /// 令牌摘要（由调用方计算，作为主键）。
    pub token_hash: String,
    /// 所属用户 id。
    pub user_id: String,
    /// 签发时间（Unix 毫秒）。
    pub created_at: i64,
    /// 过期时间（Unix 毫秒）；当前时间 `>= expires_at` 即失效。
    pub expires_at: i64,
}

/// [`crate::SqliteStore::issue_token`] 的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAuthToken {
    /// 所属用户 id；用户须已存在（外键约束）。
    pub user_id: String,
    /// 令牌摘要；不能为空白串。
    pub token_hash: String,
    /// 过期时间（Unix 毫秒），必须晚于签发时刻。
    pub expires_at: i64,
}

impl NewAuthToken {
    /// 以所属用户、令牌摘要与过期时间创建输入。
    pub fn new(user_id: impl Into<String>, token_hash: impl Into<String>, expires_at: i64) -> Self {
        Self {
            user_id: user_id.into(),
            token_hash: token_hash.into(),
            expires_at,
        }
    }
}

/// 一个设置项：键、JSON 值与最近更新时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setting {
    /// 设置键（区分大小写，按原样保存，不能为空白串）。
    pub key: String,
    /// 设置值（任意 JSON）。
    pub value: serde_json::Value,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}
