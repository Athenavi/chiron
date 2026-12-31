//! `todo_write`：真实维护当前会话的任务清单（会话隔离、校验、上限、可观察状态）。
//!
//! 每次调用提交**完整清单**，整份替换该会话上一份清单；任何一项不合法都会整份拒绝且不改动
//! 已保存状态。状态存放在进程内的 [`TodoStore`] 中，按 `ToolContext::session_id` 隔离，只保留
//! 最近 [`TODO_MAX_SESSIONS`] 个会话；重启后不保留（不做持久化）。注册表使用进程级的
//! [`TodoStore::global`]，所以网关每个回合重新构造工具注册表后，同一会话仍能看到并整体替换
//! 上一回合写入的清单。
//!
//! 状态不通过模型消息历史回放，而是由每次调用的 tool result 返回（`todos` / `count` /
//! `revision` / `summary` / `rendered`），宿主也可以直接调用 [`TodoStore::snapshot`] 读取。
//! 现有 `EventType::TodoUpdated` 事件类型保持不变；工具本身没有事件通道，不额外伪造事件。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::reject_unknown_arguments;

/// 工具名。
pub const TODO_WRITE_TOOL: &str = "todo_write";
/// 单份清单最多的条目数。
pub const TODO_MAX_ITEMS: usize = 50;
/// 单条 `content` 最大字节数。
pub const TODO_MAX_CONTENT_BYTES: usize = 2048;
/// 进程内最多保留的会话清单数量（超出后淘汰最久未更新的会话）。
pub const TODO_MAX_SESSIONS: usize = 128;

/// 条目状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    /// 待处理。
    Pending,
    /// 进行中。
    InProgress,
    /// 已完成。
    Completed,
}

impl TodoStatus {
    /// 全部规范取值（schema 枚举顺序）。
    pub const ALL: [TodoStatus; 3] = [
        TodoStatus::Pending,
        TodoStatus::InProgress,
        TodoStatus::Completed,
    ];

    /// 规范字符串值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }

    /// 解析规范值或常见别名（英文/中文）；无法识别返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "pending" | "todo" | "待处理" | "待办" | "未开始" => Some(Self::Pending),
            "in_progress" | "in-progress" | "doing" | "进行中" | "开始" => {
                Some(Self::InProgress)
            }
            "completed" | "done" | "完成" | "已完成" => Some(Self::Completed),
            _ => None,
        }
    }

    fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[~]",
            Self::Completed => "[x]",
        }
    }
}

/// 一条已校验的待办事项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TodoItem {
    /// 任务描述（已去除首尾空白）。
    pub content: String,
    /// 规范状态。
    pub status: TodoStatus,
}

/// 清单各状态的数量汇总。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct TodoSummary {
    /// 待处理数量。
    pub pending: usize,
    /// 进行中数量。
    pub in_progress: usize,
    /// 已完成数量。
    pub completed: usize,
}

/// 某个会话某一时刻的清单快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TodoSnapshot {
    /// 清单条目（按提交顺序）。
    pub todos: Vec<TodoItem>,
    /// 条目数。
    pub count: usize,
    /// 该会话的递增修订号（首次写入为 1，每次成功替换加 1）。
    pub revision: u64,
    /// 各状态数量。
    pub summary: TodoSummary,
}

#[derive(Debug, Default)]
struct Board {
    todos: Vec<TodoItem>,
    revision: u64,
}

#[derive(Debug, Default)]
struct StoreInner {
    boards: HashMap<String, (u64, Board)>,
    tick: u64,
}

fn summarize(todos: &[TodoItem]) -> TodoSummary {
    let mut summary = TodoSummary::default();
    for todo in todos {
        match todo.status {
            TodoStatus::Pending => summary.pending += 1,
            TodoStatus::InProgress => summary.in_progress += 1,
            TodoStatus::Completed => summary.completed += 1,
        }
    }
    summary
}

fn snapshot_of(board: &Board) -> TodoSnapshot {
    TodoSnapshot {
        todos: board.todos.clone(),
        count: board.todos.len(),
        revision: board.revision,
        summary: summarize(&board.todos),
    }
}

/// 进程内会话级清单存储；克隆共享同一份状态。
#[derive(Clone)]
pub struct TodoStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl Default for TodoStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TodoStore {
    /// 新建独立的空存储（测试或自定义装配用；不与其他存储共享）。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StoreInner::default())),
        }
    }

    /// 进程级共享存储：同一进程内跨回合、跨工具注册表实例保留同一会话的清单。
    pub fn global() -> Self {
        static GLOBAL: OnceLock<TodoStore> = OnceLock::new();
        GLOBAL.get_or_init(TodoStore::new).clone()
    }

    fn lock(&self) -> MutexGuard<'_, StoreInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 整份替换某会话的清单，返回替换后的快照；修订号递增。
    ///
    /// 条目应已通过校验；这里不执行内容校验（[`TodoWriteTool`] 负责）。
    pub fn replace(&self, session_id: &str, todos: Vec<TodoItem>) -> TodoSnapshot {
        let mut inner = self.lock();
        inner.tick = inner.tick.wrapping_add(1);
        let tick = inner.tick;
        let snapshot = {
            let entry = inner
                .boards
                .entry(session_id.to_owned())
                .or_insert_with(|| (tick, Board::default()));
            entry.0 = tick;
            entry.1.todos = todos;
            entry.1.revision = entry.1.revision.wrapping_add(1);
            snapshot_of(&entry.1)
        };
        // 控制进程内保留的会话数量：淘汰最久未写入的会话（当前会话除外）。
        while inner.boards.len() > TODO_MAX_SESSIONS {
            let oldest = inner
                .boards
                .iter()
                .filter(|(id, _)| id.as_str() != session_id)
                .min_by_key(|(_, (touch, _))| *touch)
                .map(|(id, _)| id.to_owned());
            match oldest {
                Some(id) => {
                    inner.boards.remove(&id);
                }
                None => break,
            }
        }
        snapshot
    }

    /// 读取某会话当前清单；从未写入返回 `None`。
    pub fn snapshot(&self, session_id: &str) -> Option<TodoSnapshot> {
        let inner = self.lock();
        inner
            .boards
            .get(session_id)
            .map(|(_, board)| snapshot_of(board))
    }

    /// 删除某会话的清单（宿主在会话结束时显式清理用）；返回是否存在。
    pub fn clear(&self, session_id: &str) -> bool {
        self.lock().boards.remove(session_id).is_some()
    }

    /// 当前存储保留的会话数量。
    pub fn session_count(&self) -> usize {
        self.lock().boards.len()
    }
}

fn render_checklist(todos: &[TodoItem]) -> String {
    todos
        .iter()
        .map(|todo| format!("{} {}", todo.status.marker(), todo.content))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 校验 `todos` 参数并返回规范化条目；任何错误都不修改已保存状态。
fn parse_todos(arguments: &Map<String, Value>) -> Result<Vec<TodoItem>, ToolError> {
    reject_unknown_arguments(arguments, &["todos"])?;
    let value = arguments
        .get("todos")
        .ok_or_else(|| ToolError::new("missing required argument 'todos'"))?;
    let Value::Array(items) = value else {
        return Err(ToolError::new("argument 'todos' must be an array"));
    };
    if items.is_empty() {
        return Err(ToolError::new("todos must be a non-empty list"));
    }
    if items.len() > TODO_MAX_ITEMS {
        return Err(ToolError::new(format!(
            "todos must contain at most {TODO_MAX_ITEMS} items (got {})",
            items.len()
        )));
    }

    let mut todos = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(fields) = item else {
            return Err(ToolError::new(format!("todos[{index}] must be an object")));
        };
        for key in fields.keys() {
            if key != "content" && key != "status" {
                return Err(ToolError::new(format!(
                    "todos[{index}] has unknown field '{key}'"
                )));
            }
        }
        let content = match fields.get("content") {
            Some(Value::String(text)) => text.trim().to_owned(),
            Some(_) => {
                return Err(ToolError::new(format!(
                    "todos[{index}].content must be a string"
                )));
            }
            None => {
                return Err(ToolError::new(format!(
                    "todos[{index}] is missing required field 'content'"
                )));
            }
        };
        if content.is_empty() {
            return Err(ToolError::new(format!(
                "todos[{index}].content must not be empty"
            )));
        }
        if content.contains('\0') {
            return Err(ToolError::new(format!(
                "todos[{index}].content must not contain NUL bytes"
            )));
        }
        if content.len() > TODO_MAX_CONTENT_BYTES {
            return Err(ToolError::new(format!(
                "todos[{index}].content exceeds the {TODO_MAX_CONTENT_BYTES} byte limit"
            )));
        }
        let raw_status = match fields.get("status") {
            Some(Value::String(text)) => text.as_str(),
            Some(_) => {
                return Err(ToolError::new(format!(
                    "todos[{index}].status must be a string"
                )));
            }
            None => {
                return Err(ToolError::new(format!(
                    "todos[{index}] is missing required field 'status'"
                )));
            }
        };
        let status = TodoStatus::parse(raw_status).ok_or_else(|| {
            ToolError::new(format!(
                "todos[{index}].status must be one of pending, in_progress, completed"
            ))
        })?;
        todos.push(TodoItem { content, status });
    }
    Ok(todos)
}

/// 任务清单工具：提交完整清单并整份替换当前会话的清单（不需要审批）。
pub struct TodoWriteTool {
    store: TodoStore,
}

impl TodoWriteTool {
    /// 使用给定存储构造（注册表使用 [`TodoStore::global`]；测试可传入独立存储）。
    pub fn new(store: TodoStore) -> Self {
        Self { store }
    }

    /// 底层存储句柄，供宿主读取快照或显式清理。
    pub fn store(&self) -> &TodoStore {
        &self.store
    }
}

impl Tool for TodoWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TODO_WRITE_TOOL.to_owned(),
            description: format!(
                "Create or replace the task list for the current session (stored in memory; not persisted across restarts). Pass the FULL list every time: it replaces the previous list for this session. Every item MUST have both `content` and `status` (pending, in_progress, completed; common aliases such as todo/doing/done are normalized). Use this for multi-step work: mark an item in_progress when you start it and completed as soon as you finish it. Call it at most once per assistant message; parallel writes would overwrite each other. At most {TODO_MAX_ITEMS} items; content is limited to {TODO_MAX_CONTENT_BYTES} bytes; the list must not be empty. Invalid input is rejected atomically and leaves the previous list unchanged. Returns the stored list with count, revision, per-status summary and a rendered checklist. The list is isolated per session and requires no approval."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "description": "Complete task list; replaces the stored list for this session. 1 to 50 items.",
                        "minItems": 1,
                        "maxItems": TODO_MAX_ITEMS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {
                                    "type": "string",
                                    "description": "What to do. Must not be empty; max 2048 bytes."
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"],
                                    "description": "pending / in_progress / completed."
                                }
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("todo_write requires an active turn context")) })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let todos = parse_todos(&arguments)?;
            let rendered = render_checklist(&todos);
            // 校验全部通过后才写入，保证非法调用不会留下半份清单或虚假的成功。
            let snapshot = self.store.replace(&context.session_id, todos);
            Ok(json!({
                "todos": &snapshot.todos,
                "count": snapshot.count,
                "revision": snapshot.revision,
                "summary": snapshot.summary,
                "rendered": rendered,
            })
            .to_string())
        })
    }
}
