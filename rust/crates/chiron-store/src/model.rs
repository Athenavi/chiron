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
