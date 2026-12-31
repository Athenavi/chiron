//! 对话会话存储抽象。
//!
//! 最小闭环：进程内存储（[`InMemorySessionStore`]）；桌面持久化实现
//! [`crate::SqliteSessionStore`] 通过同一个 [`SessionStore`] trait 接入，路由与处理器无需改动。
//!
//! 所有操作（会话与消息）都按已认证 [`AuthUser`] 的 `id` + `tenant_id` 作用域隔离；跨用户/
//! 跨租户的读写返回 `None`/`false` 或 [`MessageOutcome::NotFound`]（路由按 404 处理），存储
//! 本身不提供未作用域入口。`user` 消息只能经 [`SessionStore::try_append_user_message`] 追加；
//! `assistant` / `tool` 消息只能由 Agent 回合经 [`SessionStore::try_append_agent_message`]
//! 内部写入，HTTP 入口不暴露这些角色。
//!
//! 消息的原始 `metadata`（Agent 历史回放所需的工具调用/结果 JSON）只经
//! [`SessionStore::try_list_agent_messages`] / [`SessionStore::try_append_agent_message_with_metadata`]
//! 读写，原始文本永不进入对外响应。[`MessageRecord`]、[`SessionStore::try_list_messages`]
//! 与 HTTP 响应只按角色投影严格校验的白名单工具字段：`assistant` 可带 `tool_calls`
//! （`id` / `name` / `arguments`），`tool` 可带 `tool_call_id` / `is_error`；未知 metadata 键、
//! 角色不匹配或损坏的 metadata 均被安全忽略。
//!
//! 时间戳使用 RFC 3339 UTC 字符串（秒精度），不引入 `chrono` 依赖。

use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::auth::AuthUser;
use crate::config::{
    DEFAULT_SESSION_TITLE, MESSAGE_ID_PREFIX, MESSAGE_ROLE_ASSISTANT, MESSAGE_ROLE_TOOL,
    MESSAGE_ROLE_USER, SESSION_ID_PREFIX, SESSION_TITLE_MAX_CHARS,
};
use crate::id::prefixed_id;

/// 一条对话会话的对外视图（字段命名对齐旧 Go / 前端 `ChatSession`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionRecord {
    /// 会话 id。
    pub id: String,
    /// 会话标题。
    pub title: String,
    /// 创建时间（RFC 3339 UTC）。
    pub created_at: String,
    /// 最近更新时间（RFC 3339 UTC）。
    pub updated_at: String,
}

/// 创建会话的入参。
#[derive(Debug, Clone)]
pub struct NewSession {
    /// 会话标题；空串由存储回落到 [`DEFAULT_SESSION_TITLE`]。
    pub title: String,
}

/// 一页会话列表（字段命名与分页参数 `limit` / `offset` 一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionPage {
    /// 当前页的会话，按创建时间倒序。
    pub items: Vec<SessionRecord>,
    /// 总数（不受分页影响）。
    pub total: usize,
    /// 本次请求的页大小。
    pub limit: usize,
    /// 本次请求的偏移量。
    pub offset: usize,
}

/// 工具调用在对外消息中的白名单投影（字段与引擎 `ToolCall` 对齐）。
///
/// `arguments` 保留内部 metadata 中的原始 JSON 字符串，不做解析或语义改写。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageToolCall {
    /// 工具调用 id（非空）。
    pub id: String,
    /// 工具名（非空）。
    pub name: String,
    /// 原始 JSON 参数文本。
    pub arguments: String,
}

/// 用户消息附带的附件安全元数据（不含内部存储键 / 路径 / 字节）。
///
/// 附件正文已经渲染进消息 `content`（与发给 Provider 的历史正文逐字节一致），客户端按
/// `id` 另行下载；这里只暴露展示与校验所需字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachment {
    /// 附件 id。
    pub id: String,
    /// 净化后的展示文件名。
    pub filename: String,
    /// 媒体类型（白名单之一）。
    pub media_type: String,
    /// 原始字节数。
    pub size: u64,
    /// 内容 SHA-256（64 位小写十六进制）。
    pub sha256: String,
}

/// 一条对话消息的对外视图（`id` / `role` / `content` / `created_at` 对齐旧 Go `Message`）。
///
/// `content` 原样保存与返回，不做 Markdown/HTML 解释；时间戳为 RFC 3339 UTC（秒精度）。
/// 原始 `metadata` 永不序列化；只按角色投影严格校验的白名单工具字段：`assistant` 可带
/// `tool_calls`，`tool` 可带 `tool_call_id` / `is_error`。普通消息与缺少有效工具 metadata 的
/// 消息不输出这些可选字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageRecord {
    /// 消息 id。
    pub id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 会话内单调递增序号（从 1 开始）。
    pub seq: i64,
    /// 消息角色；经本网关写入的记录恒为 `user`。
    pub role: String,
    /// 消息正文。
    pub content: String,
    /// 创建时间（RFC 3339 UTC）。
    pub created_at: String,
    /// assistant 消息携带的工具调用（仅 assistant 角色 metadata 校验通过时存在）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<MessageToolCall>,
    /// tool 消息对应的工具调用 id（仅 tool 角色 metadata 校验通过时存在）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// tool 消息是否为错误结果（仅 tool 角色 metadata 校验通过时存在）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// 用户消息附带的附件元数据（仅 user 角色 metadata 校验通过时存在）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachment>,
}

impl MessageRecord {
    /// 按消息角色从内部 `metadata` 投影白名单工具字段；原始 metadata 不保留。
    ///
    /// 角色不匹配、metadata 缺失/空白/非法或字段不合法时保持空默认值，不 panic。
    pub(crate) fn project_tool_metadata(&mut self, metadata: Option<&str>) {
        self.tool_calls = parse_assistant_tool_calls(&self.role, metadata).unwrap_or_default();
        self.tool_call_id = None;
        self.is_error = None;
        if let Some((tool_call_id, is_error)) = parse_tool_result(&self.role, metadata) {
            self.tool_call_id = Some(tool_call_id);
            self.is_error = Some(is_error);
        }
        self.attachments = parse_user_attachments(&self.role, metadata);
    }
}

/// `messages.metadata` 中 assistant 工具调用的落库/解析形态。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AssistantToolCallsMetadata {
    pub(crate) tool_calls: Vec<MessageToolCall>,
}

/// `messages.metadata` 中工具结果的落库/解析形态。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ToolResultMetadata {
    pub(crate) tool_call_id: String,
    pub(crate) is_error: bool,
}

/// 仅对 `assistant` 角色解析 metadata 中的工具调用白名单。
///
/// 缺失、空白、非法 JSON、字段类型不符，或任一调用缺 `id` / `name` 时返回 `None`（不 panic）；
/// 解析成功时只保留 `id` / `name` / `arguments`，未知键与额外字段被忽略。该规则同时供 Agent
/// 历史回放与对外消息投影使用，避免两处解析漂移。
pub(crate) fn parse_assistant_tool_calls(
    role: &str,
    metadata: Option<&str>,
) -> Option<Vec<MessageToolCall>> {
    if role != MESSAGE_ROLE_ASSISTANT {
        return None;
    }
    let raw = metadata.filter(|raw| !raw.trim().is_empty())?;
    let metadata = serde_json::from_str::<AssistantToolCallsMetadata>(raw).ok()?;
    metadata
        .tool_calls
        .into_iter()
        .map(|call| {
            if call.id.trim().is_empty() || call.name.trim().is_empty() {
                None
            } else {
                Some(call)
            }
        })
        .collect()
}

/// 仅对 `tool` 角色解析 metadata 中的 `tool_call_id` / `is_error`。
///
/// 缺失、空白、非法 JSON、字段缺失/类型不符或 `tool_call_id` 为空白时返回 `None`；未知键
/// 被忽略。对外投影只在该严格解析成功时输出字段，旧消息不会用消息 id 或默认 `false`
/// 伪造工具调用信息（Agent 历史回放的回退规则由调用方单独应用）。
pub(crate) fn parse_tool_result(role: &str, metadata: Option<&str>) -> Option<(String, bool)> {
    if role != MESSAGE_ROLE_TOOL {
        return None;
    }
    let raw = metadata.filter(|raw| !raw.trim().is_empty())?;
    let metadata = serde_json::from_str::<ToolResultMetadata>(raw).ok()?;
    (!metadata.tool_call_id.trim().is_empty()).then_some((metadata.tool_call_id, metadata.is_error))
}

/// `messages.metadata` 中用户附件的落库/解析形态。
#[derive(Debug, Serialize, Deserialize)]
struct UserAttachmentsMetadata {
    #[serde(default)]
    attachments: Vec<MessageAttachment>,
}

/// 仅对 `user` 角色解析 metadata 中的附件元数据白名单。
///
/// 缺失、空白、非法 JSON 或字段不符时返回空；未知键被忽略；逐项过滤掉缺少 id / 文件名 /
/// 类型或摘要长度不正确的条目。原始 metadata 不保留、不进入响应。
pub(crate) fn parse_user_attachments(role: &str, metadata: Option<&str>) -> Vec<MessageAttachment> {
    if role != MESSAGE_ROLE_USER {
        return Vec::new();
    }
    let Some(raw) = metadata.filter(|raw| !raw.trim().is_empty()) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<UserAttachmentsMetadata>(raw) else {
        return Vec::new();
    };
    parsed
        .attachments
        .into_iter()
        .filter(|attachment| {
            !attachment.id.trim().is_empty()
                && !attachment.filename.trim().is_empty()
                && !attachment.media_type.trim().is_empty()
                && attachment.sha256.len() == 64
        })
        .collect()
}

/// Agent 历史回放使用的内部消息视图：在对外消息字段之外附带原始 `metadata`。
///
/// 只用于网关内部与 [`SessionStore`] 实现之间传递；`metadata` 是 `messages.metadata` 列的
/// 原始 JSON 文本，只供历史回放与白名单投影解析，不会原样出现在 [`MessageRecord`] 或任何
/// HTTP 响应中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMessageRecord {
    /// 消息 id（旧工具消息缺失元数据时用作 `tool_call_id` 回退）。
    pub id: String,
    /// 会话内单调递增序号（从 1 开始）。
    pub seq: i64,
    /// 消息角色。
    pub role: String,
    /// 消息正文。
    pub content: String,
    /// 内部元数据（JSON 文本）；旧消息或未写入时为 `None`。
    pub metadata: Option<String>,
}

impl From<MessageRecord> for AgentMessageRecord {
    fn from(record: MessageRecord) -> Self {
        Self {
            id: record.id,
            seq: record.seq,
            role: record.role,
            content: record.content,
            metadata: None,
        }
    }
}

/// 一个会话的全部消息，按 `seq` 升序排列。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageList {
    /// 消息列表（按 `seq` 升序）。
    pub items: Vec<MessageRecord>,
    /// 消息总数。
    pub total: usize,
}

/// 消息存储操作的结果：成功、会话不可见（路由按 404）或存储不可用（路由按 500）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageOutcome<T> {
    /// 操作成功。
    Ok(T),
    /// 会话不存在，或不属于当前用户/租户（含无效归属）。
    NotFound,
    /// 存储不可用，或实现未提供消息能力。
    Unavailable,
}

/// 回合终态（与 `turns.status` 列及回合响应 `status` 的取值一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnTerminalStatus {
    /// 正常完成。
    Completed,
    /// 失败（Provider 失败、流中断等）。
    Failed,
    /// 被取消（含回合超时）。
    Cancelled,
}

impl TurnTerminalStatus {
    /// 落库与响应使用的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => crate::config::TURN_STATUS_COMPLETED,
            Self::Failed => crate::config::TURN_STATUS_FAILED,
            Self::Cancelled => crate::config::TURN_STATUS_CANCELLED,
        }
    }
}

/// 由 Agent 运行时内部写入的消息角色；HTTP 入口不能直接选择这些角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMessageRole {
    /// `assistant`。
    Assistant,
    /// `tool`。
    Tool,
}

impl AgentMessageRole {
    /// 落库使用的角色字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assistant => crate::config::MESSAGE_ROLE_ASSISTANT,
            Self::Tool => crate::config::MESSAGE_ROLE_TOOL,
        }
    }
}

/// [`SessionStore::try_finish_turn`] 的终态、错误与 token 用量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnFinish<'a> {
    /// 回合终态。
    pub status: TurnTerminalStatus,
    /// 失败/取消时的文案（已由调用方脱敏与截断）。
    pub error: Option<&'a str>,
    /// 输入 token 数。
    pub input_tokens: u64,
    /// 输出 token 数。
    pub output_tokens: u64,
}

/// 会话存储（按已认证用户作用域隔离）。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享），并且只读写
/// `user.id` 与 `user.tenant_id` 同时匹配的记录。调用方必须传入从有效 Bearer 解析出的
/// [`AuthUser`]，不能自行拼接归属字段。
pub trait SessionStore: Send + Sync {
    /// 按创建时间倒序分页列出当前用户/租户的会话。
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage;
    /// 可失败的会话列表；默认委托给 [`SessionStore::list`]。
    ///
    /// 持久化实现返回 `None` 表示存储不可用，调用方应拒绝请求而不是返回空列表。
    fn try_list(&self, user: &AuthUser, limit: usize, offset: usize) -> Option<SessionPage> {
        Some(self.list(user, limit, offset))
    }
    /// 为当前用户/租户创建会话并返回落库后的记录。
    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord;
    /// 可失败的会话创建；默认委托给 [`SessionStore::create`]。
    ///
    /// 持久化实现返回 `None` 表示会话未落库，调用方应拒绝请求。
    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        Some(self.create(user, input))
    }
    /// 按 id 查询当前用户/租户的会话；不存在或不属于当前范围返回 `None`。
    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord>;
    /// 重命名当前用户/租户的会话；不存在或不属于当前范围返回 `None`。
    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord>;
    /// 可失败的重命名；区分“会话不在当前范围 / 不存在”（路由 404）与“存储不可用”（路由 500）。
    ///
    /// 默认实现委托给 [`SessionStore::rename`] 并把 `None` 视为不存在，以兼容只实现旧方法
    /// 的存储；持久化实现应覆盖它，在存储故障时返回 [`MessageOutcome::Unavailable`]。
    fn try_rename(&self, user: &AuthUser, id: &str, title: &str) -> MessageOutcome<SessionRecord> {
        match self.rename(user, id, title) {
            Some(record) => MessageOutcome::Ok(record),
            None => MessageOutcome::NotFound,
        }
    }
    /// 删除当前用户/租户的会话；返回它此前是否存在。
    fn delete(&self, user: &AuthUser, id: &str) -> bool;
    /// 按 `seq` 升序列出当前用户/租户某个会话的全部消息。
    ///
    /// 会话不存在或不属于当前范围返回 [`MessageOutcome::NotFound`]。默认返回
    /// [`MessageOutcome::Unavailable`]（未实现消息能力的存储不会被当作空会话），
    /// 因此新增此能力不会破坏既有实现。
    fn try_list_messages(
        &self,
        _user: &AuthUser,
        _session_id: &str,
    ) -> MessageOutcome<MessageList> {
        MessageOutcome::Unavailable
    }
    /// 供 Agent 历史回放读取当前用户/租户某个会话的消息（含内部 `metadata`）。
    ///
    /// 只在网关内部使用；对外消息接口仍走 [`SessionStore::try_list_messages`] 与
    /// [`MessageRecord`]，不会泄露原始 `metadata`（对外只投影白名单工具字段）。默认实现委托
    /// [`SessionStore::try_list_messages`] 并把 `metadata` 视为缺失（`None`），以兼容只实现旧
    /// 消息方法的存储；SQLite 适配器直接读取 `messages.metadata`。作用域语义与
    /// [`SessionStore::try_list_messages`] 相同。
    fn try_list_agent_messages(
        &self,
        user: &AuthUser,
        session_id: &str,
    ) -> MessageOutcome<Vec<AgentMessageRecord>> {
        match self.try_list_messages(user, session_id) {
            MessageOutcome::Ok(list) => MessageOutcome::Ok(
                list.items
                    .into_iter()
                    .map(AgentMessageRecord::from)
                    .collect(),
            ),
            MessageOutcome::NotFound => MessageOutcome::NotFound,
            MessageOutcome::Unavailable => MessageOutcome::Unavailable,
        }
    }
    /// 以当前用户/租户身份向会话追加一条 `role=user` 消息，并刷新会话 `updated_at`。
    ///
    /// `content` 由调用方校验后原样保存；同一会话内 `seq` 单调递增。默认返回
    /// [`MessageOutcome::Unavailable`]；会话不存在或不属于当前范围返回
    /// [`MessageOutcome::NotFound`]，且不产生任何写入。
    fn try_append_user_message(
        &self,
        _user: &AuthUser,
        _session_id: &str,
        _content: &str,
    ) -> MessageOutcome<MessageRecord> {
        MessageOutcome::Unavailable
    }
    /// 以当前用户/租户身份向会话追加一条内部角色（`assistant` / `tool`）消息。
    ///
    /// 只供 Agent 回合写入，不接受 `user` 角色（`user` 消息只走
    /// [`SessionStore::try_append_user_message`]）。实现必须在事务内分配会话内递增 `seq`、
    /// 刷新会话 `updated_at`，并像其他消息方法一样校验归属。默认返回
    /// [`MessageOutcome::Unavailable`]；SQLite 适配器实现该能力。
    fn try_append_agent_message(
        &self,
        _user: &AuthUser,
        _session_id: &str,
        _role: AgentMessageRole,
        _content: &str,
    ) -> MessageOutcome<MessageRecord> {
        MessageOutcome::Unavailable
    }
    /// 与 [`SessionStore::try_append_agent_message`] 相同，但附带写入 `messages.metadata`。
    ///
    /// `metadata` 是 Agent 历史回放用的内部 JSON 文本；原始文本不进入 [`MessageRecord`] 或
    /// HTTP 响应（对外只按角色投影白名单工具字段）。`None` 时不写元数据。默认实现忽略
    /// `metadata` 并委托旧方法，以兼容未实现该能力的存储；SQLite 适配器把它写入
    /// `messages.metadata`。
    fn try_append_agent_message_with_metadata(
        &self,
        user: &AuthUser,
        session_id: &str,
        role: AgentMessageRole,
        content: &str,
        _metadata: Option<&str>,
    ) -> MessageOutcome<MessageRecord> {
        self.try_append_agent_message(user, session_id, role, content)
    }
    /// 在当前用户/租户的会话下新建一个 `running` 回合，使用调用方给定的回合 id。
    ///
    /// 回合 id 需与运行时事件 id 前缀一致。会话不存在或不属于当前范围返回
    /// [`MessageOutcome::NotFound`]；默认返回 [`MessageOutcome::Unavailable`]。
    fn try_create_turn(
        &self,
        _user: &AuthUser,
        _session_id: &str,
        _turn_id: &str,
        _model: Option<&str>,
    ) -> MessageOutcome<()> {
        MessageOutcome::Unavailable
    }
    /// 把当前用户/租户会话下的回合置为终态，写入错误文案与 token 用量。
    ///
    /// 回合不属于该会话或会话不在当前范围内返回 [`MessageOutcome::NotFound`]；默认返回
    /// [`MessageOutcome::Unavailable`]。
    fn try_finish_turn(
        &self,
        _user: &AuthUser,
        _session_id: &str,
        _turn_id: &str,
        _finish: &TurnFinish<'_>,
    ) -> MessageOutcome<()> {
        MessageOutcome::Unavailable
    }
    /// 为当前用户/租户的会话与回合追加一条运行事件。
    ///
    /// `kind` 为事件类型（如 `text` / `done`），`payload` 必须是合法 JSON 文本（序列化后的
    /// 事件）；会话或回合不属于当前范围返回 [`MessageOutcome::NotFound`]；默认返回
    /// [`MessageOutcome::Unavailable`]。
    fn try_append_run_event(
        &self,
        _user: &AuthUser,
        _session_id: &str,
        _turn_id: &str,
        _kind: &str,
        _payload: &str,
    ) -> MessageOutcome<()> {
        MessageOutcome::Unavailable
    }
}

/// 一条带归属的进程内会话记录。
#[derive(Debug, Clone)]
struct StoredSession {
    owner_id: String,
    tenant_id: i64,
    record: SessionRecord,
    messages: Vec<MessageRecord>,
}

impl StoredSession {
    fn belongs_to(&self, user: &AuthUser) -> bool {
        self.owner_id.as_str() == user.id.as_str() && self.tenant_id == user.tenant_id
    }
}

/// 进程内会话存储：按创建顺序追加，列表返回倒序。
#[derive(Debug, Default)]
pub struct InMemorySessionStore {
    records: Mutex<Vec<StoredSession>>,
}

impl InMemorySessionStore {
    /// 创建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<StoredSession>> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SessionStore for InMemorySessionStore {
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage {
        if !valid_scope(user) {
            return SessionPage {
                items: Vec::new(),
                total: 0,
                limit,
                offset,
            };
        }
        let records = self.lock();
        let matching = records
            .iter()
            .filter(|stored| stored.belongs_to(user))
            .collect::<Vec<_>>();
        let total = matching.len();
        let items = matching
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .map(|stored| stored.record.clone())
            .collect::<Vec<_>>();
        SessionPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord {
        match self.try_create(user, input.clone()) {
            Some(record) => record,
            None => fallback_record(&input.title),
        }
    }

    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        let record = new_record(&input.title);
        self.lock().push(StoredSession {
            owner_id: user.id.clone(),
            tenant_id: user.tenant_id,
            record: record.clone(),
            messages: Vec::new(),
        });
        Some(record)
    }

    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        self.lock()
            .iter()
            .find(|stored| stored.belongs_to(user) && stored.record.id == id)
            .map(|stored| stored.record.clone())
    }

    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        let mut records = self.lock();
        let stored = records
            .iter_mut()
            .find(|stored| stored.belongs_to(user) && stored.record.id == id)?;
        stored.record.title = title.to_owned();
        stored.record.updated_at = now_rfc3339();
        Some(stored.record.clone())
    }

    fn delete(&self, user: &AuthUser, id: &str) -> bool {
        if !valid_scope(user) {
            return false;
        }
        let mut records = self.lock();
        let before = records.len();
        records.retain(|stored| !(stored.belongs_to(user) && stored.record.id == id));
        records.len() != before
    }

    fn try_list_messages(&self, user: &AuthUser, session_id: &str) -> MessageOutcome<MessageList> {
        if !valid_scope(user) {
            return MessageOutcome::NotFound;
        }
        let records = self.lock();
        let Some(stored) = records
            .iter()
            .find(|stored| stored.belongs_to(user) && stored.record.id == session_id)
        else {
            return MessageOutcome::NotFound;
        };
        let items = stored.messages.clone();
        MessageOutcome::Ok(MessageList {
            total: items.len(),
            items,
        })
    }

    fn try_append_user_message(
        &self,
        user: &AuthUser,
        session_id: &str,
        content: &str,
    ) -> MessageOutcome<MessageRecord> {
        if !valid_scope(user) {
            return MessageOutcome::NotFound;
        }
        let mut records = self.lock();
        let Some(stored) = records
            .iter_mut()
            .find(|stored| stored.belongs_to(user) && stored.record.id == session_id)
        else {
            return MessageOutcome::NotFound;
        };
        let seq = stored.messages.last().map_or(1, |last| last.seq + 1);
        let created_at = now_rfc3339();
        let message = MessageRecord {
            id: prefixed_id(MESSAGE_ID_PREFIX),
            session_id: stored.record.id.clone(),
            seq,
            role: MESSAGE_ROLE_USER.to_owned(),
            content: content.to_owned(),
            created_at: created_at.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: None,
            attachments: Vec::new(),
        };
        stored.record.updated_at = created_at;
        stored.messages.push(message.clone());
        MessageOutcome::Ok(message)
    }
}

/// 认证范围必须同时有非空用户 id 与正租户 id，否则 fail-closed。
fn valid_scope(user: &AuthUser) -> bool {
    !user.id.trim().is_empty() && user.tenant_id > 0
}

/// 以标题生成一条新会话记录（含 id 与时间戳）。
fn new_record(raw_title: &str) -> SessionRecord {
    let timestamp = now_rfc3339();
    SessionRecord {
        id: prefixed_id(SESSION_ID_PREFIX),
        title: title_from_input(raw_title),
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

/// 存储不可用时的占位记录：id 为空，路由据此拒绝而不把它当作成功。
fn fallback_record(raw_title: &str) -> SessionRecord {
    let timestamp = now_rfc3339();
    SessionRecord {
        id: String::new(),
        title: title_from_input(raw_title),
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

/// 存储层只做防御性标题规整：空标题用默认值，超长截断（真正的拒绝发生在处理器）。
fn title_from_input(raw: &str) -> String {
    match normalize_title(raw) {
        Some(title) => title,
        None => raw.trim().chars().take(SESSION_TITLE_MAX_CHARS).collect(),
    }
}

/// 规整会话标题：空标题回落到 [`DEFAULT_SESSION_TITLE`]，超长返回 `None`。
pub fn normalize_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_SESSION_TITLE.to_owned());
    }
    if trimmed.chars().count() > SESSION_TITLE_MAX_CHARS {
        return None;
    }
    Some(trimmed.to_owned())
}

/// 当前时间（RFC 3339 UTC，秒精度）。
pub(crate) fn now_rfc3339() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    rfc3339_utc(seconds)
}

/// 把 Unix 秒格式化成 `YYYY-MM-DDTHH:MM:SSZ`（不引入日期库依赖）。
pub fn rfc3339_utc(unix_seconds: u64) -> String {
    let days = unix_seconds / 86_400;
    let remaining = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remaining / 3600;
    let minute = (remaining % 3600) / 60;
    let second = remaining % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant 的 `civil_from_days` 算法：Unix 天数 → (年, 月, 日)。
fn civil_from_days(days: u64) -> (i64, u32, u32) {
    let z = i64::try_from(days).unwrap_or(i64::MAX) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, tenant_id: i64) -> AuthUser {
        AuthUser {
            id: id.to_owned(),
            email: format!("{id}@example.com"),
            username: String::new(),
            name: id.to_owned(),
            nickname: id.to_owned(),
            role: "member".to_owned(),
            tenant_id,
            password_set: true,
            must_change_password: false,
        }
    }

    #[test]
    fn create_get_and_delete_roundtrip() {
        let store = InMemorySessionStore::new();
        let user = user("alice", 1);
        let record = store.create(
            &user,
            NewSession {
                title: "  First chat  ".to_owned(),
            },
        );

        assert!(record.id.starts_with(SESSION_ID_PREFIX));
        assert_eq!(record.title, "First chat");
        assert_eq!(record.created_at, record.updated_at);
        assert!(record.created_at.ends_with('Z'));
        assert_eq!(store.get(&user, &record.id), Some(record.clone()));

        assert!(store.delete(&user, &record.id));
        assert!(!store.delete(&user, &record.id));
        assert!(store.get(&user, &record.id).is_none());
    }

    #[test]
    fn blank_title_falls_back_to_the_default() {
        let store = InMemorySessionStore::new();
        let record = store.create(
            &user("alice", 1),
            NewSession {
                title: "   ".to_owned(),
            },
        );
        assert_eq!(record.title, DEFAULT_SESSION_TITLE);
    }

    #[test]
    fn oversized_title_is_truncated_by_the_store() {
        let store = InMemorySessionStore::new();
        let record = store.create(
            &user("alice", 1),
            NewSession {
                title: "x".repeat(SESSION_TITLE_MAX_CHARS + 10),
            },
        );
        assert_eq!(record.title.chars().count(), SESSION_TITLE_MAX_CHARS);
    }

    #[test]
    fn list_is_newest_first_and_paginates() {
        let store = InMemorySessionStore::new();
        let user = user("alice", 1);
        let ids: Vec<String> = (0..3)
            .map(|index| {
                store
                    .create(
                        &user,
                        NewSession {
                            title: format!("chat {index}"),
                        },
                    )
                    .id
            })
            .collect();

        let first_page = store.list(&user, 2, 0);
        assert_eq!(first_page.total, 3);
        assert_eq!(first_page.limit, 2);
        assert_eq!(first_page.offset, 0);
        assert_eq!(
            first_page.items.iter().map(|r| &r.id).collect::<Vec<_>>(),
            vec![&ids[2], &ids[1]]
        );

        let second_page = store.list(&user, 2, 2);
        assert_eq!(second_page.total, 3);
        assert_eq!(
            second_page.items.iter().map(|r| &r.id).collect::<Vec<_>>(),
            vec![&ids[0]]
        );

        let beyond = store.list(&user, 2, 10);
        assert!(beyond.items.is_empty());
        assert_eq!(beyond.total, 3);
    }

    #[test]
    fn sessions_are_isolated_by_user_and_tenant() {
        let store = InMemorySessionStore::new();
        let alice = user("alice", 1);
        let bob = user("bob", 1);
        let alice_elsewhere = user("alice", 2);

        let alice_record = store.create(
            &alice,
            NewSession {
                title: "alice".to_owned(),
            },
        );
        let bob_record = store.create(
            &bob,
            NewSession {
                title: "bob".to_owned(),
            },
        );
        let elsewhere_record = store.create(
            &alice_elsewhere,
            NewSession {
                title: "elsewhere".to_owned(),
            },
        );

        assert_eq!(store.list(&alice, 10, 0).total, 1);
        assert_eq!(store.list(&bob, 10, 0).total, 1);
        assert_eq!(store.list(&alice_elsewhere, 10, 0).total, 1);
        assert_eq!(
            store.get(&alice, &alice_record.id),
            Some(alice_record.clone())
        );
        assert!(store.get(&bob, &alice_record.id).is_none());
        assert!(store.get(&alice_elsewhere, &alice_record.id).is_none());

        assert!(store.rename(&bob, &alice_record.id, "hijacked").is_none());
        assert!(
            store
                .rename(&alice_elsewhere, &alice_record.id, "hijacked")
                .is_none()
        );
        assert!(!store.delete(&bob, &alice_record.id));
        assert!(!store.delete(&alice_elsewhere, &alice_record.id));
        assert_eq!(
            store.get(&alice, &alice_record.id),
            Some(alice_record.clone())
        );

        let renamed = store
            .rename(&alice, &alice_record.id, "alice renamed")
            .expect("owner may rename");
        assert_eq!(renamed.title, "alice renamed");
        assert!(store.delete(&alice, &alice_record.id));
        assert!(store.get(&alice, &alice_record.id).is_none());
        assert_eq!(store.get(&bob, &bob_record.id), Some(bob_record));
        assert_eq!(
            store.get(&alice_elsewhere, &elsewhere_record.id),
            Some(elsewhere_record)
        );
    }

    #[test]
    fn blank_user_or_non_positive_tenant_cannot_read_or_write() {
        let store = InMemorySessionStore::new();
        let owner = user("alice", 1);
        let record = store.create(
            &owner,
            NewSession {
                title: "owned".to_owned(),
            },
        );
        for invalid in [user("   ", 1), user("alice", 0), user("alice", -1)] {
            assert!(
                store
                    .try_create(
                        &invalid,
                        NewSession {
                            title: "must fail".to_owned(),
                        },
                    )
                    .is_none()
            );
            let page = store.list(&invalid, 10, 0);
            assert_eq!(page.total, 0);
            assert!(page.items.is_empty());
            assert!(store.get(&invalid, &record.id).is_none());
            assert!(store.rename(&invalid, &record.id, "x").is_none());
            assert!(!store.delete(&invalid, &record.id));
        }
        assert_eq!(store.list(&owner, 10, 0).total, 1);
    }

    #[test]
    fn normalize_title_accepts_defaults_and_rejects_overflow() {
        assert_eq!(
            normalize_title("   "),
            Some(DEFAULT_SESSION_TITLE.to_owned())
        );
        assert_eq!(normalize_title(" hi "), Some("hi".to_owned()));
        assert!(normalize_title(&"y".repeat(SESSION_TITLE_MAX_CHARS)).is_some());
        assert!(normalize_title(&"y".repeat(SESSION_TITLE_MAX_CHARS + 1)).is_none());
    }

    #[test]
    fn rfc3339_matches_known_timestamps() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // 闰年 2 月 29 日。
        assert_eq!(rfc3339_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn messages_are_appended_in_seq_order_and_read_back() {
        let store = InMemorySessionStore::new();
        let alice = user("alice", 1);
        let session = store.create(
            &alice,
            NewSession {
                title: "with messages".to_owned(),
            },
        );

        assert_eq!(
            store.try_list_messages(&alice, &session.id),
            MessageOutcome::Ok(MessageList {
                items: Vec::new(),
                total: 0,
            })
        );

        // 正文原样保存（保留首尾空白、Markdown/HTML 字符与 JSON 文本），不做解释。
        let first_content = "  hello <b>world</b> & {\"json\":true}\nsecond line  ";
        let MessageOutcome::Ok(first) =
            store.try_append_user_message(&alice, &session.id, first_content)
        else {
            panic!("owner must be able to append a message");
        };
        assert!(first.id.starts_with(MESSAGE_ID_PREFIX));
        assert_eq!(first.session_id, session.id);
        assert_eq!(first.seq, 1);
        assert_eq!(first.role, MESSAGE_ROLE_USER);
        assert_eq!(first.content, first_content);
        assert!(first.tool_calls.is_empty());
        assert_eq!(first.tool_call_id, None);
        assert_eq!(first.is_error, None);
        assert!(first.created_at.ends_with('Z'));
        assert_eq!(first.created_at.len(), 20);
        let encoded = serde_json::to_value(&first).expect("serialize user message");
        assert_eq!(
            encoded,
            serde_json::json!({
                "id": first.id.clone(),
                "session_id": first.session_id.clone(),
                "seq": first.seq,
                "role": MESSAGE_ROLE_USER,
                "content": first_content,
                "created_at": first.created_at.clone(),
            }),
            "ordinary messages keep their original public fields"
        );
        assert_eq!(
            store
                .get(&alice, &session.id)
                .expect("session exists")
                .updated_at,
            first.created_at
        );

        let MessageOutcome::Ok(second) =
            store.try_append_user_message(&alice, &session.id, "第二条 🙂")
        else {
            panic!("owner must be able to append a second message");
        };
        assert_eq!(second.seq, 2);
        assert_eq!(second.role, MESSAGE_ROLE_USER);
        assert_eq!(second.content, "第二条 🙂");
        assert_ne!(second.id, first.id);
        assert_eq!(
            store
                .get(&alice, &session.id)
                .expect("session exists")
                .updated_at,
            second.created_at
        );

        assert_eq!(
            store.try_list_messages(&alice, &session.id),
            MessageOutcome::Ok(MessageList {
                items: vec![first, second],
                total: 2,
            })
        );
    }

    #[test]
    fn messages_are_isolated_and_cascade_when_the_session_is_deleted() {
        let store = InMemorySessionStore::new();
        let alice = user("alice", 1);
        let bob = user("bob", 1);
        let alice_elsewhere = user("alice", 2);
        let first = store.create(
            &alice,
            NewSession {
                title: "first".to_owned(),
            },
        );
        let second = store.create(
            &alice,
            NewSession {
                title: "second".to_owned(),
            },
        );
        let MessageOutcome::Ok(first_message) =
            store.try_append_user_message(&alice, &first.id, "first secret")
        else {
            panic!("append first");
        };
        let MessageOutcome::Ok(second_message) =
            store.try_append_user_message(&alice, &second.id, "second secret")
        else {
            panic!("append second");
        };

        for intruder in [
            &bob,
            &alice_elsewhere,
            &user("   ", 1),
            &user("alice", 0),
            &user("alice", -1),
        ] {
            assert_eq!(
                store.try_list_messages(intruder, &first.id),
                MessageOutcome::NotFound
            );
            assert_eq!(
                store.try_append_user_message(intruder, &first.id, "hijack"),
                MessageOutcome::NotFound
            );
        }
        assert_eq!(
            store.try_list_messages(&alice, "sess_missing"),
            MessageOutcome::NotFound
        );
        assert_eq!(
            store.try_append_user_message(&alice, "sess_missing", "x"),
            MessageOutcome::NotFound
        );
        assert_eq!(
            store.try_list_messages(&alice, &first.id),
            MessageOutcome::Ok(MessageList {
                items: vec![first_message],
                total: 1,
            })
        );

        // 删除会话同时清掉它的消息；其他会话不受影响。
        assert!(store.delete(&alice, &first.id));
        assert_eq!(
            store.try_list_messages(&alice, &first.id),
            MessageOutcome::NotFound
        );
        assert_eq!(
            store.try_append_user_message(&alice, &first.id, "after delete"),
            MessageOutcome::NotFound
        );
        assert_eq!(
            store.try_list_messages(&alice, &second.id),
            MessageOutcome::Ok(MessageList {
                items: vec![second_message],
                total: 1,
            })
        );
    }

    /// 只实现必需会话方法的外部存储：消息能力沿用 trait 默认实现。
    struct SessionsOnlyStore;

    impl SessionStore for SessionsOnlyStore {
        fn list(&self, _user: &AuthUser, limit: usize, offset: usize) -> SessionPage {
            SessionPage {
                items: Vec::new(),
                total: 0,
                limit,
                offset,
            }
        }

        fn create(&self, _user: &AuthUser, _input: NewSession) -> SessionRecord {
            new_record("")
        }

        fn get(&self, _user: &AuthUser, _id: &str) -> Option<SessionRecord> {
            None
        }

        fn rename(&self, _user: &AuthUser, _id: &str, _title: &str) -> Option<SessionRecord> {
            None
        }

        fn delete(&self, _user: &AuthUser, _id: &str) -> bool {
            false
        }
    }

    #[test]
    fn message_methods_default_to_unavailable_for_existing_implementations() {
        let store = SessionsOnlyStore;
        let alice = user("alice", 1);
        assert_eq!(
            store.try_list_messages(&alice, "sess_any"),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_list_agent_messages(&alice, "sess_any"),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_append_user_message(&alice, "sess_any", "hi"),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_append_agent_message(&alice, "sess_any", AgentMessageRole::Assistant, "hi"),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_append_agent_message_with_metadata(
                &alice,
                "sess_any",
                AgentMessageRole::Assistant,
                "hi",
                Some("{}"),
            ),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_create_turn(&alice, "sess_any", "turn_any", None),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_finish_turn(
                &alice,
                "sess_any",
                "turn_any",
                &TurnFinish {
                    status: TurnTerminalStatus::Completed,
                    error: None,
                    input_tokens: 0,
                    output_tokens: 0,
                },
            ),
            MessageOutcome::Unavailable
        );
        assert_eq!(
            store.try_append_run_event(&alice, "sess_any", "turn_any", "done", "{}"),
            MessageOutcome::Unavailable
        );
    }

    #[test]
    fn agent_history_default_methods_delegate_without_metadata() {
        let store = InMemorySessionStore::new();
        let alice = user("alice", 1);
        let session = store.create(
            &alice,
            NewSession {
                title: "defaults".to_owned(),
            },
        );
        let MessageOutcome::Ok(first) = store.try_append_user_message(&alice, &session.id, "hello")
        else {
            panic!("append message");
        };
        assert_eq!(
            store.try_list_agent_messages(&alice, &session.id),
            MessageOutcome::Ok(vec![AgentMessageRecord {
                id: first.id,
                seq: first.seq,
                role: first.role,
                content: first.content,
                metadata: None,
            }])
        );
        assert_eq!(
            store.try_list_agent_messages(&alice, "sess_missing"),
            MessageOutcome::NotFound
        );
        // InMemory 不实现内部角色写入，带 metadata 的默认方法沿旧路径返回 Unavailable。
        assert_eq!(
            store.try_append_agent_message_with_metadata(
                &alice,
                &session.id,
                AgentMessageRole::Tool,
                "output",
                Some(r#"{"tool_call_id":"call_1","is_error":false}"#),
            ),
            MessageOutcome::Unavailable
        );
    }

    fn public_message(role: &str, content: &str, metadata: Option<&str>) -> MessageRecord {
        let mut record = MessageRecord {
            id: "msg_1".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 1,
            role: role.to_owned(),
            content: content.to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: None,
            attachments: Vec::new(),
        };
        record.project_tool_metadata(metadata);
        record
    }

    #[test]
    fn tool_metadata_projection_is_whitelisted_role_scoped_and_safe() {
        let assistant_metadata = r#"{
            "secret": "assistant-secret",
            "tool_calls": [
                {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}", "extra": "hidden"},
                {"id": "call_2", "name": "read", "arguments": "{}"}
            ]
        }"#;
        let assistant = public_message("assistant", "", Some(assistant_metadata));
        assert_eq!(
            assistant.tool_calls,
            vec![
                MessageToolCall {
                    id: "call_1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: r#"{"value":"original"}"#.to_owned(),
                },
                MessageToolCall {
                    id: "call_2".to_owned(),
                    name: "read".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ]
        );
        assert_eq!(assistant.tool_call_id, None);
        assert_eq!(assistant.is_error, None);
        let encoded = serde_json::to_value(&assistant).expect("serialize assistant message");
        assert_eq!(
            encoded,
            serde_json::json!({
                "id": "msg_1",
                "session_id": "sess_1",
                "seq": 1,
                "role": "assistant",
                "content": "",
                "created_at": "2026-01-01T00:00:00Z",
                "tool_calls": [
                    {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}"},
                    {"id": "call_2", "name": "read", "arguments": "{}"}
                ]
            })
        );
        let encoded = encoded.to_string();
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("hidden"));
        assert!(!encoded.contains("metadata"));

        let tool = public_message(
            "tool",
            "tool output",
            Some(r#"{"tool_call_id":"call_1","is_error":true,"secret":"tool-secret"}"#),
        );
        assert!(tool.tool_calls.is_empty());
        assert_eq!(tool.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(tool.is_error, Some(true));
        let encoded = serde_json::to_value(&tool).expect("serialize tool message");
        assert_eq!(
            encoded,
            serde_json::json!({
                "id": "msg_1",
                "session_id": "sess_1",
                "seq": 1,
                "role": "tool",
                "content": "tool output",
                "created_at": "2026-01-01T00:00:00Z",
                "tool_call_id": "call_1",
                "is_error": true
            })
        );

        // 旧 tool 消息没有 metadata 时不输出字段，也不伪造消息 id 或 is_error=false。
        let legacy_tool = public_message("tool", "legacy output", None);
        assert_eq!(legacy_tool.tool_call_id, None);
        assert_eq!(legacy_tool.is_error, None);
        let encoded = serde_json::to_value(&legacy_tool).expect("serialize legacy tool message");
        let mut keys = encoded
            .as_object()
            .expect("message object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        // 不依赖 serde_json 的 map 实现（preserve_order 关闭时会按键排序）。
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["content", "created_at", "id", "role", "seq", "session_id"]
        );

        // 角色隔离：user 消息即使带工具 metadata 也不投影任何工具字段。
        let user = public_message(
            "user",
            "hello",
            Some(
                r#"{"tool_calls":[{"id":"x","name":"echo","arguments":"{}"}],"tool_call_id":"x","is_error":true}"#,
            ),
        );
        assert!(user.tool_calls.is_empty());
        assert_eq!(user.tool_call_id, None);
        assert_eq!(user.is_error, None);

        // assistant 不会接受 tool 结果 metadata；tool 不会接受 assistant 工具调用 metadata。
        let assistant = public_message(
            "assistant",
            "plain",
            Some(r#"{"tool_call_id":"call_1","is_error":true}"#),
        );
        assert!(assistant.tool_calls.is_empty());
        assert_eq!(assistant.tool_call_id, None);
        assert_eq!(assistant.is_error, None);
        let tool = public_message(
            "tool",
            "output",
            Some(r#"{"tool_calls":[{"id":"call_1","name":"echo","arguments":"{}"}]}"#),
        );
        assert!(tool.tool_calls.is_empty());
        assert_eq!(tool.tool_call_id, None);
        assert_eq!(tool.is_error, None);
    }

    #[test]
    fn malformed_tool_metadata_projects_no_fields_and_never_panics() {
        for metadata in [
            "not-json",
            "",
            "   ",
            "{}",
            r#"{"tool_calls":null}"#,
            r#"{"tool_calls":[{"id":"ok","name":"echo","arguments":"{}"},{"id":"","name":"bad","arguments":"{}"}]}"#,
            r#"{"tool_calls":[{"id":"ok","name":"  ","arguments":"{}"}]}"#,
            r#"{"tool_calls":[{"id":"ok","name":"echo","arguments":{}}]}"#,
        ] {
            let assistant = public_message("assistant", "keep me", Some(metadata));
            assert!(
                assistant.tool_calls.is_empty(),
                "assistant metadata must fall back safely: {metadata}"
            );
        }
        for metadata in [
            "not-json",
            "",
            "   ",
            "{}",
            r#"{"tool_call_id":"call_1"}"#,
            r#"{"tool_call_id":"call_1","is_error":"yes"}"#,
            r#"{"tool_call_id":"call_1","is_error":1}"#,
            r#"{"tool_call_id":7,"is_error":true}"#,
            r#"{"tool_call_id":"   ","is_error":true}"#,
        ] {
            let tool = public_message("tool", "tool output", Some(metadata));
            assert!(tool.tool_calls.is_empty());
            assert_eq!(tool.tool_call_id, None, "tool metadata: {metadata}");
            assert_eq!(tool.is_error, None, "tool metadata: {metadata}");
        }
    }
}
