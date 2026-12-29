//! 数据模型与写入型入参。
//!
//! Rust 侧字段一律 `snake_case`，`serde` 序列化为 `camelCase` 以对齐旧 HTTP/IPC API。

use serde::{Deserialize, Serialize};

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
}

/// [`crate::SqliteStore::create_session`] 的输入。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSession {
    /// 指定 id；`None` 时由 [`crate::new_id`] 生成。
    pub id: Option<String>,
    /// 会话标题。
    pub title: String,
    /// 模型名。
    pub model: Option<String>,
}

impl NewSession {
    /// 以标题创建输入。
    pub fn new(title: impl Into<String>) -> Self {
        Self {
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

/// [`crate::SqliteStore::append_message`] 的输入。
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

/// [`crate::SqliteStore::create_turn`] 的输入。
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

/// [`crate::SqliteStore::finish_turn`] 的输入：终态、错误与 token 用量。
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

/// [`crate::SqliteStore::append_event`] 的输入。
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
