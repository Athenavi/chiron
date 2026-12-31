//! Agents 页面（DSH 内容列风格的自包含 GPUI 页面实体）。
//!
//! 本文件是 Agents 页面的第一切片，**不依赖** `AppShell` 的私有字段，桌面与 wasm 共用：
//!
//! - [`AgentsPage`]：公开 GPUI 实体（`Entity<AgentsPage>`），构造参数为
//!   `(client, DshTheme, Lang)`，提供 `set_theme` / `set_theme_name` / `set_lang`、
//!   `refresh` 与 `ensure_loaded`，并通过 [`AgentsEvent`] 向宿主上报未认证与真实
//!   one-shot 新建的会话。
//! - [`AgentsController`]：无 GPUI 依赖的状态机：加载 / 分页（加载更多）/ 启用状态筛选 /
//!   关键词搜索 / 创建 / 编辑 / 启停 / 删除二次确认 / 真实 one-shot 运行 / 未认证与错误态，
//!   可在无窗口环境测试。
//! - [`AgentDataSource`]：页面需要的最小数据源抽象；[`ClientAgentDataSource`] 包装真实
//!   `ChironClient`，测试注入本地 fake，不访问网络。
//!
//! # 真实数据与边界
//!
//! 页面展示与修改的都是网关 `/v1/agents*` 返回的真实、按用户 + 租户隔离的个人 Agent
//! Profile（schema v10 的 `agents` 表）：
//!
//! - 列表 / 加载更多：真实 `list_agents`（`limit=20&offset=已加载条数`）；
//! - 搜索：真实 `list_agents` 的 `q` 参数，是**关键词子串过滤**（空白分词、全部命中名称 /
//!   描述；不含指令正文），不是语义检索，也没有 embedding；
//! - 筛选：真实 `enabled=true|false` 参数；
//! - 创建：`POST /v1/agents`，`enabled=true`；服务端固定 `visibility=private`；
//! - 编辑：真实 `PATCH /v1/agents/{id}`，只改名称 / 描述 / 指令 / 模型引用 / 工具名；
//! - 启停：真实 `PATCH /v1/agents/{id}` + `{"enabled":bool}`，失败保留原状态并显示错误；
//! - 删除：真实 `DELETE /v1/agents/{id}`，需要二次点击确认；
//! - 运行：真实 `POST /v1/agents/{id}/run`（`run_agent`），消息上限 48 KiB（与网关
//!   `MESSAGE_CONTENT_MAX_BYTES` 一致，客户端也会在本地拒绝空白/超长消息）。同步等待结束后
//!   展示真实 `turn` 状态（completed / failed / cancelled）、新会话 id、Agent 名称、token 用量、
//!   助手/工具消息文本与脱敏后的 `turn.error`；不伪造运行历史或取消按钮；
//! - 未认证（401 或客户端本地未认证）/ 403 / 400 / 404 / 409 / 5xx / 传输失败都显示
//!   真实错误与重试，不伪装成空列表或成功；收到未认证时向宿主发出
//!   [`AgentsEvent::Unauthenticated`]。
//!
//! ## 已保存但尚未在运行时生效的字段
//!
//! - `model`：仅保存模型名引用；当前网关使用进程级单一 Provider，按 Agent 切换模型尚未实现。
//! - `tools`：仅保存工具名列表；当前回合工具集来自进程级 `ToolRegistry`，不是工具白名单，
//!   不会按 Profile 过滤或授权工具。
//! - `visibility`：只允许 `private`（仅归属用户可见），没有 team / public 共享。
//!
//! 所以页面在编辑器与列表中明确标注“仅保存”，不把这些字段渲染成已生效的模型选择器或工具
//! 授权开关。运行面板同样提示“使用网关当前 Provider 与工具集”。
//!
//! **本页仍没有**取消运行、运行历史 / 异步任务、复制、共享或导入导出按钮；页内以说明文字
//! 标明尚未提供，绝不做假按钮。运行由后端按当前认证用户重新读取 Profile：停用返回 409
//! `agent_disabled`（UI 分类为“Agent 已停用”）、不存在或跨用户/租户返回 404、缺少
//! `chat:write` 返回 403；页面只显示三语分类文案，不转发原始内部错误或密钥。
//!
//! 启用的 Profile 只会在**一次真实 Agent 回合**中把 `instructions` 作为临时 system 消息交给
//! Provider（由网关在执行前读取并校验启用状态，不写入消息历史、不绑定后续 Chat 回合）；
//! `instructions` 是不可信文本，只交给模型，不会被执行、加载为脚本或授予权限。
//! 运行会新建一个归属当前用户、标题为 Profile 名称的会话并保存 user / assistant 消息，
//! 该会话会出现在 Chat 的会话列表中；页面在结果里如实显示会话 id 作为查看线索，并在拿到真实
//! 会话后发出 [`AgentsEvent::SessionCreated`]，由 Shell 通过 `GET /v1/sessions` 刷新 Chat
//! 的会话列表（本页不内嵌 Chat 导航，也不伪造历史列表或本地 session）。
//!
//! # 视觉
//!
//! 960px 内容列、`bg.base` 页面背景、0.5px 中性描边卡片（`layer_1` + `border.l2`）、
//! `DSH_RADIUS_XL` / `MD` / `LG` 圆角、单色反白主按钮。筛选 / 行内操作是带 `Role::Button`、
//! `tab_index`、`track_focus` 的元素，GPUI 为聚焦元素合成 Enter/Space 点击；按钮 / 输入框复用
//! [`crate::components`] 的 DSH 组件，并对 disabled / loading / hover 状态给出明确样式。
//! 所有横向行都使用 `.flex_row_dir(cx)`，在 `ar` 下遵循右到左布局；颜色、字体、间距全部来自
//! [`DshPalette`] / [`crate::dsh_tokens`]。页内小表覆盖中 / 英 / 阿三语（数据本身不做机器翻译）。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 构造（client 需已注入；theme / lang 取 AppShell 当前值）
//! let agents = cx.new(|_| AgentsPage::new(client.clone(), dsh_theme, lang));
//! // 订阅未认证事件，并让 Shell 刷新 Chat 会话列表：
//! let _sub = cx.subscribe(&agents, |shell: &mut AppShell, _page, event: &AgentsEvent, cx| {
//!     match event {
//!         AgentsEvent::Unauthenticated => { /* 切到登录流程 / 标记 auth_required */ }
//!         AgentsEvent::SessionCreated => { /* 真实 GET /v1/sessions 刷新 Chat 列表 */ }
//!     }
//!     cx.notify();
//! });
//! // 渲染：把 Entity<AgentsPage> 放进主区域（Agents 导航项）：.child(agents.clone())
//! // 主题 / 语言切换时同步：
//! agents.update(cx, |page, cx| {
//!     page.set_theme_name(theme);
//!     page.set_lang(lang);
//!     page.ensure_loaded(cx);
//!     cx.notify();
//! });
//! // 每次进入页面可调用 ensure_loaded（幂等）或 refresh（强制重新加载）。
//! ```
//!
//! 页面本身不切换导航；未登录时显示明确的未认证态并发出事件，由 Shell 决定如何进入登录流程。
//! 本文件未在真实窗口或浏览器中验证视觉效果。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES, AGENT_MODEL_MAX_CHARS,
    AGENT_NAME_MAX_CHARS, AGENT_RUN_MESSAGE_MAX_BYTES, AGENT_SEARCH_MAX_CHARS,
    AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT, AgentPage, AgentProfile, AgentQuery,
    AgentRunResult, ChironClient, ClientError, CreateAgentRequest, UpdateAgentRequest,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Button, ButtonSize, IconButton, InputField, TextareaField, apply_type, color,
    keyed_focus_handle,
};
use crate::dsh_theme::{DshPalette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_TITLE_M,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// 列表每页条数（与网关默认值一致）。
pub const AGENTS_PAGE_LIMIT: u32 = 20;
/// Agents 内容列最大宽度（DSH 页面容器 960px）。
const AGENTS_CONTENT_WIDTH: f32 = 960.0;
/// 行内指令预览的最大字符数（仅展示，不改变存储内容）。
const INSTRUCTIONS_PREVIEW_CHARS: usize = 160;
/// 行内工具名摘要的最大字符数（仅展示，不改变存储内容）。
const TOOLS_PREVIEW_CHARS: usize = 120;

// ---------------------------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------------------------

/// 页面数据源 future。
///
/// native 与 `ChironClient` 的 `async_trait` 一致要求 `Send`；wasm 上不要求 `Send`。
#[cfg(not(target_arch = "wasm32"))]
pub type AgentsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 页面数据源 future（wasm 版本，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type AgentsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Agents 页面需要的最小数据源抽象。
///
/// 每个方法直接返回客户端原始结果，失败由调用方显式映射为错误态；实现不得把失败变成
/// “空列表 / 成功”。测试可注入本地 fake，无需网络或 GPUI。
pub trait AgentDataSource: Send + Sync {
    /// 拉取一页 Agent Profile（`GET /v1/agents`）。
    fn list_agents(&self, query: AgentQuery) -> AgentsFuture<'_, Result<AgentPage, ClientError>>;

    /// 创建 Agent Profile（`POST /v1/agents`）。
    fn create_agent(
        &self,
        request: CreateAgentRequest,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>>;

    /// 局部更新 Agent Profile（`PATCH /v1/agents/{id}`）。
    fn update_agent(
        &self,
        id: String,
        request: UpdateAgentRequest,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>>;

    /// 启用 / 停用 Agent Profile（`PATCH /v1/agents/{id}` + `{"enabled":bool}`）。
    fn set_agent_enabled(
        &self,
        id: String,
        enabled: bool,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>>;

    /// 删除 Agent Profile（`DELETE /v1/agents/{id}`）。
    fn delete_agent(&self, id: String) -> AgentsFuture<'_, Result<(), ClientError>>;

    /// 用当前用户已启用的 Profile 发起一次真实同步 Agent 回合
    /// （`POST /v1/agents/{id}/run` 请求体 `{"message":"..."}`）。
    fn run_agent(
        &self,
        id: String,
        message: String,
    ) -> AgentsFuture<'_, Result<AgentRunResult, ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`AgentDataSource`]。
pub struct ClientAgentDataSource {
    client: Arc<dyn ChironClient>,
}

impl ClientAgentDataSource {
    /// 包装真实客户端；不缓存数据、不读取任何环境变量。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }

    /// 底层客户端。
    pub fn client(&self) -> &Arc<dyn ChironClient> {
        &self.client
    }
}

impl AgentDataSource for ClientAgentDataSource {
    fn list_agents(&self, query: AgentQuery) -> AgentsFuture<'_, Result<AgentPage, ClientError>> {
        Box::pin(async move { self.client.list_agents(&query).await })
    }

    fn create_agent(
        &self,
        request: CreateAgentRequest,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
        Box::pin(async move { self.client.create_agent(&request).await })
    }

    fn update_agent(
        &self,
        id: String,
        request: UpdateAgentRequest,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
        Box::pin(async move { self.client.update_agent(&id, &request).await })
    }

    fn set_agent_enabled(
        &self,
        id: String,
        enabled: bool,
    ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
        Box::pin(async move { self.client.set_agent_enabled(&id, enabled).await })
    }

    fn delete_agent(&self, id: String) -> AgentsFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_agent(&id).await })
    }

    fn run_agent(
        &self,
        id: String,
        message: String,
    ) -> AgentsFuture<'_, Result<AgentRunResult, ClientError>> {
        Box::pin(async move { self.client.run_agent(&id, &message).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientAgentDataSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------------------------
// 失败与草稿校验（无 GPUI 依赖）
// ---------------------------------------------------------------------------------------------

/// 页面错误分类；渲染时映射为三语文案，不直接展示底层错误文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentFailure {
    /// 未登录或会话已过期（401 / client 本地未认证）。
    Unauthenticated,
    /// 当前角色没有 `chat:read` / `chat:write`（403）。
    Forbidden,
    /// 输入被网关拒绝（400 / 413 / 422）。
    InvalidInput,
    /// Agent 不存在或属于其他用户 / 租户（404）。
    NotFound,
    /// 自己的 Agent 已停用，后端拒绝运行（409 `agent_disabled`）。
    Disabled,
    /// 同作用域重名（409）。
    Conflict,
    /// 当前客户端 / 网关不支持该接口。
    Unsupported,
    /// 存储不可用（5xx）。
    Storage,
    /// 传输失败、响应格式错误等其余情况。
    Other,
}

impl AgentFailure {
    /// 把真实 client 错误映射为页面错误分类。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, code, .. } => match *status {
                400 | 413 | 422 => Self::InvalidInput,
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 if code.as_deref() == Some("agent_disabled") => Self::Disabled,
                409 => Self::Conflict,
                500..=599 => Self::Storage,
                _ => Self::Other,
            },
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }

    /// 是否属于“可安全重试”的存储 / 传输错误。
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Storage | Self::Other)
    }
}

/// 本地草稿校验问题；在发请求前拦截明显非法输入（网关仍会再校验一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentDraftProblem {
    /// 名称去空白后为空。
    NameRequired,
    /// 名称超过 100 字符。
    NameTooLong,
    /// 描述超过 1000 字符。
    DescriptionTooLong,
    /// 指令为空或仅空白。
    InstructionsRequired,
    /// 指令超过 16 KiB。
    InstructionsTooLong,
    /// 模型引用超过 200 字符。
    ModelTooLong,
    /// 工具去重后超过 32 个。
    TooManyTools,
    /// 单个工具名超过 100 字符。
    ToolTooLong,
    /// 任一字段包含 NUL。
    Nul,
}

/// 通过本地校验、可提交的 Agent 草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDraft {
    /// 去空白后的名称。
    pub name: String,
    /// 去空白后的描述（可为空）。
    pub description: String,
    /// 原样保留的指令正文。
    pub instructions: String,
    /// 去空白后的模型引用；空串归一为 `None`。
    pub model: Option<String>,
    /// 解析、去空白、去重后的工具名列表。
    pub tools: Vec<String>,
}

/// 把逗号（`,` / `，`）或换行分隔的工具名输入解析为去空白、去重后的列表。
pub fn parse_tools(raw: &str) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    for part in raw.split([',', '，', '\n', '\r']) {
        let tool = part.trim();
        if tool.is_empty() {
            continue;
        }
        if !tools.iter().any(|existing| existing == tool) {
            tools.push(tool.to_owned());
        }
    }
    tools
}

/// 校验名称 / 描述 / 指令 / 模型引用 / 工具名并返回规范化草稿；不合法时返回第一个问题。
///
/// 只做本地拦截，不替代网关校验：名称 1..=100 字符、描述 <=1000 字符、指令非空且 UTF-8
/// 字节数 <=16 KiB、模型引用 <=200 字符、工具 <=32 个且每个 <=100 字符，任何字段不得含
/// NUL。指令正文原样保留。
pub fn validate_agent_draft(
    name: &str,
    description: &str,
    instructions: &str,
    model_raw: &str,
    tools_raw: &str,
) -> Result<AgentDraft, AgentDraftProblem> {
    if [name, description, instructions, model_raw, tools_raw]
        .iter()
        .any(|field| field.contains('\0'))
    {
        return Err(AgentDraftProblem::Nul);
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(AgentDraftProblem::NameRequired);
    }
    if name.chars().count() > AGENT_NAME_MAX_CHARS {
        return Err(AgentDraftProblem::NameTooLong);
    }
    let description = description.trim();
    if description.chars().count() > AGENT_DESCRIPTION_MAX_CHARS {
        return Err(AgentDraftProblem::DescriptionTooLong);
    }
    if instructions.trim().is_empty() {
        return Err(AgentDraftProblem::InstructionsRequired);
    }
    if instructions.len() > AGENT_INSTRUCTIONS_MAX_BYTES {
        return Err(AgentDraftProblem::InstructionsTooLong);
    }
    let model = model_raw.trim();
    if model.chars().count() > AGENT_MODEL_MAX_CHARS {
        return Err(AgentDraftProblem::ModelTooLong);
    }
    let model = (!model.is_empty()).then(|| model.to_owned());
    let tools = parse_tools(tools_raw);
    if tools.len() > AGENT_TOOLS_MAX_COUNT {
        return Err(AgentDraftProblem::TooManyTools);
    }
    if tools
        .iter()
        .any(|tool| tool.chars().count() > AGENT_TOOL_NAME_MAX_CHARS)
    {
        return Err(AgentDraftProblem::ToolTooLong);
    }
    Ok(AgentDraft {
        name: name.to_owned(),
        description: description.to_owned(),
        instructions: instructions.to_owned(),
        model,
        tools,
    })
}

/// 由已校验草稿构造创建请求（新 Profile 默认启用、可见性由服务端固定为 private）。
pub fn create_request_from_draft(draft: &AgentDraft) -> CreateAgentRequest {
    let mut request = CreateAgentRequest::new(&draft.name, &draft.instructions)
        .with_description(&draft.description)
        .with_tools(draft.tools.clone());
    if let Some(model) = &draft.model {
        request = request.with_model(model);
    }
    request
}

/// 由已校验草稿构造更新请求（更新全部内容字段，不改变启用状态）。
///
/// 空模型引用会被编码为显式清除（`model: null`），不会把旧的模型引用留在服务端。
pub fn update_request_from_draft(draft: &AgentDraft) -> UpdateAgentRequest {
    UpdateAgentRequest::new()
        .with_name(&draft.name)
        .with_description(&draft.description)
        .with_instructions(&draft.instructions)
        .with_tools(draft.tools.clone())
        .with_model(draft.model.clone().unwrap_or_default())
}

/// 本地运行消息校验问题；在发请求前拦截明显非法输入（网关仍会再校验一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentsRunProblem {
    /// 消息去空白后为空。
    Empty,
    /// 消息 UTF-8 字节数超过 [`AGENT_RUN_MESSAGE_MAX_BYTES`]（48 KiB）。
    TooLong,
    /// 消息包含 NUL 字符。
    Nul,
}

/// 校验一次运行的 user 消息并返回**原样保留**的消息（不 trim，不去改写用户输入）。
///
/// 空白消息、超过 48 KiB（UTF-8 字节）或包含 NUL 的消息在本地拒绝，不发出请求；
/// 长度上限与网关 `MESSAGE_CONTENT_MAX_BYTES` 及客户端 `AGENT_RUN_MESSAGE_MAX_BYTES` 一致。
pub fn validate_run_message(raw: &str) -> Result<String, AgentsRunProblem> {
    if raw.trim().is_empty() {
        return Err(AgentsRunProblem::Empty);
    }
    if raw.len() > AGENT_RUN_MESSAGE_MAX_BYTES {
        return Err(AgentsRunProblem::TooLong);
    }
    if raw.contains('\0') {
        return Err(AgentsRunProblem::Nul);
    }
    Ok(raw.to_owned())
}

// ---------------------------------------------------------------------------------------------
// 三语页内小表
// ---------------------------------------------------------------------------------------------

struct AgentsText {
    title: &'static str,
    subtitle: &'static str,
    new_agent: &'static str,
    refresh: &'static str,
    search_placeholder: &'static str,
    search_label: &'static str,
    clear_search: &'static str,
    all: &'static str,
    enabled_filter: &'static str,
    disabled_filter: &'static str,
    enable: &'static str,
    disable: &'static str,
    enabled_pill: &'static str,
    disabled_pill: &'static str,
    edit: &'static str,
    delete: &'static str,
    delete_confirm: &'static str,
    deleting: &'static str,
    working: &'static str,
    count_label: &'static str,
    empty_title: &'static str,
    empty_body: &'static str,
    no_results_title: &'static str,
    no_results_body: &'static str,
    clear_filters: &'static str,
    loading: &'static str,
    loading_more: &'static str,
    load_more: &'static str,
    loaded_all: &'static str,
    retry: &'static str,
    editor_new: &'static str,
    editor_edit: &'static str,
    name_label: &'static str,
    description_label: &'static str,
    instructions_label: &'static str,
    model_label: &'static str,
    tools_label: &'static str,
    name_placeholder: &'static str,
    description_placeholder: &'static str,
    instructions_placeholder: &'static str,
    model_placeholder: &'static str,
    tools_placeholder: &'static str,
    save: &'static str,
    saving: &'static str,
    cancel: &'static str,
    limits_hint: &'static str,
    fields_hint: &'static str,
    unsupported_note: &'static str,
    run: &'static str,
    run_title: &'static str,
    run_message_label: &'static str,
    run_message_placeholder: &'static str,
    run_message_hint: &'static str,
    run_submit: &'static str,
    run_running: &'static str,
    run_running_body: &'static str,
    run_close: &'static str,
    run_result_title: &'static str,
    run_result_session: &'static str,
    run_result_agent: &'static str,
    run_result_tokens: &'static str,
    run_result_status: &'static str,
    run_result_no_output: &'static str,
    run_turn_status_completed: &'static str,
    run_turn_status_failed: &'static str,
    run_turn_status_cancelled: &'static str,
    run_turn_status_other: &'static str,
    run_turn_error: &'static str,
    run_current_provider_note: &'static str,
    run_view_session_note: &'static str,
    disabled_run_hint: &'static str,
    run_problem_empty: &'static str,
    run_problem_too_long: &'static str,
    run_problem_nul: &'static str,
    no_description: &'static str,
    no_model: &'static str,
    no_tools: &'static str,
    updated_label: &'static str,
    visibility_label: &'static str,
    visibility_private: &'static str,
    auth_title: &'static str,
    auth_body: &'static str,
    forbidden_title: &'static str,
    forbidden_body: &'static str,
    invalid_title: &'static str,
    invalid_body: &'static str,
    not_found_title: &'static str,
    not_found_body: &'static str,
    disabled_title: &'static str,
    disabled_body: &'static str,
    conflict_title: &'static str,
    conflict_body: &'static str,
    unsupported_title: &'static str,
    unsupported_body: &'static str,
    storage_title: &'static str,
    storage_body: &'static str,
    other_title: &'static str,
    other_body: &'static str,
    problem_name_required: &'static str,
    problem_name_too_long: &'static str,
    problem_description_too_long: &'static str,
    problem_instructions_required: &'static str,
    problem_instructions_too_long: &'static str,
    problem_model_too_long: &'static str,
    problem_too_many_tools: &'static str,
    problem_tool_too_long: &'static str,
    problem_nul: &'static str,
}

static AGENTS_TEXT_ZH: AgentsText = AgentsText {
    title: "Agents",
    subtitle: "个人 Agent Profiles：保存名称、描述、系统指令与模型/工具引用；启用的 Profile 可经网关在一次真实 Agent 回合中注入其指令。",
    new_agent: "新建 Agent",
    refresh: "刷新",
    search_placeholder: "按名称或描述搜索（关键词）",
    search_label: "搜索 Agent",
    clear_search: "清除搜索",
    all: "全部",
    enabled_filter: "已启用",
    disabled_filter: "已停用",
    enable: "启用",
    disable: "停用",
    enabled_pill: "已启用",
    disabled_pill: "已停用",
    edit: "编辑",
    delete: "删除",
    delete_confirm: "再次点击确认删除",
    deleting: "删除中…",
    working: "处理中…",
    count_label: "匹配总数",
    empty_title: "还没有 Agent Profile",
    empty_body: "创建一个带系统指令的 Profile。只有已启用的 Profile 才会在真实 Agent 回合中生效。",
    no_results_title: "没有匹配的 Agent",
    no_results_body: "换一个关键词或启用状态筛选试试。",
    clear_filters: "清除筛选",
    loading: "加载中…",
    loading_more: "正在加载更多…",
    load_more: "加载更多",
    loaded_all: "已加载全部",
    retry: "重试",
    editor_new: "新建 Agent",
    editor_edit: "编辑 Agent",
    name_label: "名称",
    description_label: "描述",
    instructions_label: "系统指令",
    model_label: "模型引用",
    tools_label: "工具名",
    name_placeholder: "例如：代码审查助手",
    description_placeholder: "可选，最多 1000 字符",
    instructions_placeholder: "交给模型的系统指令（纯文本，不会被执行）",
    model_placeholder: "可选；仅保存，不会在运行时切换模型",
    tools_placeholder: "逗号或换行分隔，最多 32 个；仅保存，不是工具白名单",
    save: "保存",
    saving: "保存中…",
    cancel: "取消",
    limits_hint: "名称 ≤100 字符，描述 ≤1000 字符，指令 ≤16 KiB，模型引用 ≤200 字符，工具 ≤32 个（每个 ≤100 字符）；搜索为名称/描述关键词子串过滤。",
    fields_hint: "模型引用与工具名仅作为配置保存：当前运行使用网关配置的 Provider 与工具集，不会按 Profile 切换模型或限制工具。可见性固定为私有（仅自己可见）。",
    unsupported_note: "尚未提供：取消、运行历史/异步任务、共享可见性或按 Agent 配置模型/工具；运行使用网关当前 Provider，不切换模型、不限制工具。",
    run: "运行",
    run_title: "运行 Agent",
    run_message_label: "消息",
    run_message_placeholder: "输入要发送给该 Agent 的消息",
    run_message_hint: "消息最多 48 KiB（UTF-8）。运行是同步 one-shot：会新建会话并执行一次真实回合，等待期间按钮禁用；不提供取消、异步任务或运行历史列表。",
    run_submit: "运行",
    run_running: "运行中…",
    run_running_body: "正在等待真实 Agent 回合完成（同步请求）。",
    run_close: "收起",
    run_result_title: "运行结果",
    run_result_session: "会话 ID",
    run_result_agent: "Agent",
    run_result_tokens: "Token（输入/输出）",
    run_result_status: "状态",
    run_result_no_output: "回合已结束，但没有返回助手或工具消息。",
    run_turn_status_completed: "已完成",
    run_turn_status_failed: "失败",
    run_turn_status_cancelled: "已取消",
    run_turn_status_other: "未知状态",
    run_turn_error: "回合错误",
    run_current_provider_note: "运行使用网关当前配置的 Provider 与工具集；Profile 的模型/工具字段不会在运行时生效。",
    run_view_session_note: "新会话已保存（标题为 Agent 名称），可在 Chat 的会话列表中找到并查看消息。本页不提供运行历史或取消入口。",
    disabled_run_hint: "已停用：启用后才能运行。",
    run_problem_empty: "请输入要运行的消息。",
    run_problem_too_long: "消息最多 48 KiB（UTF-8）。",
    run_problem_nul: "消息不能包含 NUL 字符。",
    no_description: "无描述",
    no_model: "未保存模型",
    no_tools: "未保存工具",
    updated_label: "更新时间",
    visibility_label: "可见性",
    visibility_private: "私有（仅自己可见）",
    auth_title: "需要登录",
    auth_body: "会话已失效或尚未登录，请登录后重试。",
    forbidden_title: "没有权限",
    forbidden_body: "当前账号缺少 chat:write 权限，不能修改 Agent（读取需要 chat:read）。",
    invalid_title: "输入无效",
    invalid_body: "请检查字段长度与内容后重试。",
    not_found_title: "Agent 不存在",
    not_found_body: "它可能已被删除，或不属于当前用户/租户。",
    disabled_title: "Agent 已停用",
    disabled_body: "后端拒绝了这次运行：该 Agent 当前处于停用状态。请先启用，再重新运行。",
    conflict_title: "名称冲突",
    conflict_body: "同一账号下已有同名 Agent（不区分大小写）。请换一个名称。",
    unsupported_title: "当前客户端不支持",
    unsupported_body: "此客户端实现不支持 Agents API。",
    storage_title: "存储不可用",
    storage_body: "网关存储暂时不可用，请稍后重试。",
    other_title: "操作失败",
    other_body: "请求未完成（网络、超时或响应格式错误），请重试。",
    problem_name_required: "请输入名称。",
    problem_name_too_long: "名称最多 100 字符。",
    problem_description_too_long: "描述最多 1000 字符。",
    problem_instructions_required: "请输入系统指令。",
    problem_instructions_too_long: "系统指令最多 16 KiB（UTF-8）。",
    problem_model_too_long: "模型引用最多 200 字符。",
    problem_too_many_tools: "最多保存 32 个工具名。",
    problem_tool_too_long: "单个工具名最多 100 字符。",
    problem_nul: "内容不能包含 NUL 字符。",
};

static AGENTS_TEXT_EN: AgentsText = AgentsText {
    title: "Agents",
    subtitle: "Personal agent profiles: saved name, description, system instructions, and model/tool references. An enabled profile can supply its instructions to a real agent turn through the gateway.",
    new_agent: "New agent",
    refresh: "Refresh",
    search_placeholder: "Search name or description (keywords)",
    search_label: "Search agents",
    clear_search: "Clear search",
    all: "All",
    enabled_filter: "Enabled",
    disabled_filter: "Disabled",
    enable: "Enable",
    disable: "Disable",
    enabled_pill: "Enabled",
    disabled_pill: "Disabled",
    edit: "Edit",
    delete: "Delete",
    delete_confirm: "Click again to confirm delete",
    deleting: "Deleting…",
    working: "Working…",
    count_label: "Matches",
    empty_title: "No agent profiles yet",
    empty_body: "Create a profile with system instructions. Only enabled profiles take effect in real agent turns.",
    no_results_title: "No matching agents",
    no_results_body: "Try another keyword or enabled-state filter.",
    clear_filters: "Clear filters",
    loading: "Loading…",
    loading_more: "Loading more…",
    load_more: "Load more",
    loaded_all: "All loaded",
    retry: "Retry",
    editor_new: "New agent",
    editor_edit: "Edit agent",
    name_label: "Name",
    description_label: "Description",
    instructions_label: "System instructions",
    model_label: "Model reference",
    tools_label: "Tool names",
    name_placeholder: "e.g. Code review assistant",
    description_placeholder: "Optional, up to 1000 characters",
    instructions_placeholder: "System instructions for the model (plain text, never executed)",
    model_placeholder: "Optional; saved only, does not switch the model at run time",
    tools_placeholder: "Comma or newline separated, up to 32; saved only, not a tool allowlist",
    save: "Save",
    saving: "Saving…",
    cancel: "Cancel",
    limits_hint: "Name ≤100 chars, description ≤1000 chars, instructions ≤16 KiB, model reference ≤200 chars, tools ≤32 (each ≤100 chars); search is a name/description keyword substring filter.",
    fields_hint: "Model reference and tool names are stored as configuration only: runs use the gateway's configured provider and tool registry and do not switch models or restrict tools per profile. Visibility is always private (owner only).",
    unsupported_note: "Not offered yet: cancel, run history/async jobs, shared visibility, or per-agent model/tool settings; runs use the gateway's current provider and do not switch models or restrict tools.",
    run: "Run",
    run_title: "Run agent",
    run_message_label: "Message",
    run_message_placeholder: "Message to send to this agent",
    run_message_hint: "Messages are limited to 48 KiB (UTF-8). A run is a synchronous one-shot: it creates a new session and executes one real turn while the button stays disabled; there is no cancel, async job, or run-history list.",
    run_submit: "Run",
    run_running: "Running…",
    run_running_body: "Waiting for the real agent turn to finish (synchronous request).",
    run_close: "Close",
    run_result_title: "Run result",
    run_result_session: "Session id",
    run_result_agent: "Agent",
    run_result_tokens: "Tokens (input/output)",
    run_result_status: "Status",
    run_result_no_output: "The turn finished without any assistant or tool message.",
    run_turn_status_completed: "Completed",
    run_turn_status_failed: "Failed",
    run_turn_status_cancelled: "Cancelled",
    run_turn_status_other: "Unknown status",
    run_turn_error: "Turn error",
    run_current_provider_note: "Runs use the gateway's currently configured provider and tool registry; the profile's model/tool fields do not take effect at run time.",
    run_view_session_note: "The new session is saved (titled with the agent name) and can be found with its messages in the Chat session list. This page does not offer run history or cancel.",
    disabled_run_hint: "Disabled: enable this agent before running it.",
    run_problem_empty: "Enter a message to run.",
    run_problem_too_long: "The message can be at most 48 KiB (UTF-8).",
    run_problem_nul: "The message must not contain NUL characters.",
    no_description: "No description",
    no_model: "No saved model",
    no_tools: "No saved tools",
    updated_label: "Updated",
    visibility_label: "Visibility",
    visibility_private: "private (owner only)",
    auth_title: "Sign in required",
    auth_body: "The session is missing or expired. Sign in and retry.",
    forbidden_title: "Not permitted",
    forbidden_body: "This account lacks chat:write to change agents (reading requires chat:read).",
    invalid_title: "Invalid input",
    invalid_body: "Check field lengths and content, then retry.",
    not_found_title: "Agent not found",
    not_found_body: "It may have been deleted or belongs to another user/tenant.",
    disabled_title: "Agent is disabled",
    disabled_body: "The backend rejected this run: the agent is currently disabled. Enable it first, then run again.",
    conflict_title: "Name conflict",
    conflict_body: "A profile with this name already exists for your account (case-insensitive). Choose another name.",
    unsupported_title: "Not supported by this client",
    unsupported_body: "This client implementation does not support the agents API.",
    storage_title: "Storage unavailable",
    storage_body: "Gateway storage is temporarily unavailable; retry later.",
    other_title: "Operation failed",
    other_body: "The request did not complete (network, timeout, or malformed response); retry later.",
    problem_name_required: "Enter a name.",
    problem_name_too_long: "The name can be at most 100 characters.",
    problem_description_too_long: "The description can be at most 1000 characters.",
    problem_instructions_required: "Enter system instructions.",
    problem_instructions_too_long: "Instructions can be at most 16 KiB (UTF-8).",
    problem_model_too_long: "The model reference can be at most 200 characters.",
    problem_too_many_tools: "At most 32 tool names may be saved.",
    problem_tool_too_long: "A tool name can be at most 100 characters.",
    problem_nul: "Content must not contain NUL characters.",
};

static AGENTS_TEXT_AR: AgentsText = AgentsText {
    title: "الوكلاء",
    subtitle: "ملفات تعريف وكيل شخصية: الاسم والوصف وتعليمات النظام ومراجع النموذج والأدوات. يمكن للملف المفعّل تزويد دور وكيل حقيقي بتعليماته عبر البوابة.",
    new_agent: "وكيل جديد",
    refresh: "تحديث",
    search_placeholder: "ابحث في الاسم أو الوصف (كلمات مفتاحية)",
    search_label: "بحث الوكلاء",
    clear_search: "مسح البحث",
    all: "الكل",
    enabled_filter: "مفعّلة",
    disabled_filter: "غير مفعّلة",
    enable: "تفعيل",
    disable: "تعطيل",
    enabled_pill: "مفعّل",
    disabled_pill: "غير مفعّل",
    edit: "تعديل",
    delete: "حذف",
    delete_confirm: "انقر مرة أخرى لتأكيد الحذف",
    deleting: "جارٍ الحذف…",
    working: "جارٍ العمل…",
    count_label: "الإجمالي",
    empty_title: "لا توجد ملفات وكلاء بعد",
    empty_body: "أنشئ ملفًا يحتوي على تعليمات نظام. لا تعمل إلا الملفات المفعّلة في أدوار الوكلاء الحقيقية.",
    no_results_title: "لا يوجد وكلاء مطابقون",
    no_results_body: "جرّب كلمة مفتاحية أخرى أو عامل تصفية مختلفًا للحالة.",
    clear_filters: "مسح عوامل التصفية",
    loading: "جارٍ التحميل…",
    loading_more: "جارٍ تحميل المزيد…",
    load_more: "تحميل المزيد",
    loaded_all: "تم تحميل الكل",
    retry: "إعادة المحاولة",
    editor_new: "وكيل جديد",
    editor_edit: "تعديل الوكيل",
    name_label: "الاسم",
    description_label: "الوصف",
    instructions_label: "تعليمات النظام",
    model_label: "مرجع النموذج",
    tools_label: "أسماء الأدوات",
    name_placeholder: "مثال: مساعد مراجعة الكود",
    description_placeholder: "اختياري، حتى 1000 حرف",
    instructions_placeholder: "تعليمات النظام للنموذج (نص عادي، لا يُنفَّذ)",
    model_placeholder: "اختياري؛ يُحفظ فقط ولا يبدّل النموذج عند التشغيل",
    tools_placeholder: "مفصولة بفواصل أو أسطر، حتى 32؛ تُحفظ فقط وليست قائمة سماح للأدوات",
    save: "حفظ",
    saving: "جارٍ الحفظ…",
    cancel: "إلغاء",
    limits_hint: "الاسم حتى 100 حرف، الوصف حتى 1000 حرف، التعليمات حتى 16 كيلوبايت، مرجع النموذج حتى 200 حرف، الأدوات حتى 32 (كل منها حتى 100 حرف)؛ البحث تصفية كلمات مفتاحية في الاسم والوصف.",
    fields_hint: "مرجع النموذج وأسماء الأدوات تُحفظ كإعدادات فقط: يستخدم التشغيل مزوّد البوابة وسجل أدواتها، ولا يبدّل النموذج أو يقيّد الأدوات حسب الملف. الظهور خاص دائمًا (للمالك فقط).",
    unsupported_note: "غير متاح بعد: الإلغاء، سجل التشغيل/المهام غير المتزامنة، المشاركة، أو إعداد النموذج/الأدوات لكل وكيل؛ يستخدم التشغيل مزوّد البوابة الحالي ولا يبدّل النموذج أو يقيّد الأدوات.",
    run: "تشغيل",
    run_title: "تشغيل الوكيل",
    run_message_label: "الرسالة",
    run_message_placeholder: "الرسالة التي تُرسل إلى هذا الوكيل",
    run_message_hint: "الرسالة حتى 48 كيلوبايت (UTF-8). التشغيل لمرة واحدة ومتزامن: ينشئ جلسة جديدة وينفّذ دورًا حقيقيًا واحدًا مع تعطيل الزر أثناء الانتظار؛ لا إلغاء ولا مهام غير متزامنة ولا قائمة سجل تشغيل.",
    run_submit: "تشغيل",
    run_running: "جارٍ التشغيل…",
    run_running_body: "جارٍ انتظار اكتمال دور الوكيل الحقيقي (طلب متزامن).",
    run_close: "إغلاق",
    run_result_title: "نتيجة التشغيل",
    run_result_session: "معرّف الجلسة",
    run_result_agent: "الوكيل",
    run_result_tokens: "الرموز (إدخال/إخراج)",
    run_result_status: "الحالة",
    run_result_no_output: "انتهى الدور دون أي رسالة مساعد أو أداة.",
    run_turn_status_completed: "مكتمل",
    run_turn_status_failed: "فشل",
    run_turn_status_cancelled: "ملغى",
    run_turn_status_other: "حالة غير معروفة",
    run_turn_error: "خطأ الدور",
    run_current_provider_note: "يستخدم التشغيل مزوّد البوابة وسجل الأدوات المكوّنين حاليًا؛ حقلا النموذج والأدوات في الملف لا يؤثران عند التشغيل.",
    run_view_session_note: "تُحفظ الجلسة الجديدة (بعنوان اسم الوكيل) ويمكن العثور عليها مع رسائلها في قائمة جلسات المحادثة. لا توفر هذه الصفحة سجل تشغيل أو إلغاءً.",
    disabled_run_hint: "معطّل: فعّل الوكيل قبل تشغيله.",
    run_problem_empty: "أدخل رسالة للتشغيل.",
    run_problem_too_long: "الرسالة حتى 48 كيلوبايت (UTF-8).",
    run_problem_nul: "لا يجوز أن تحتوي الرسالة على حرف NUL.",
    no_description: "بلا وصف",
    no_model: "لا نموذج محفوظ",
    no_tools: "لا أدوات محفوظة",
    updated_label: "آخر تحديث",
    visibility_label: "الظهور",
    visibility_private: "خاص (للمالك فقط)",
    auth_title: "يلزم تسجيل الدخول",
    auth_body: "الجلسة مفقودة أو منتهية. سجّل الدخول ثم أعد المحاولة.",
    forbidden_title: "غير مسموح",
    forbidden_body: "لا يملك حسابك صلاحية chat:write لتعديل الوكلاء (القراءة تتطلب chat:read).",
    invalid_title: "إدخال غير صالح",
    invalid_body: "تحقق من طول الحقول والمحتوى ثم أعد المحاولة.",
    not_found_title: "الوكيل غير موجود",
    not_found_body: "ربما حُذف أو لا يتبع حسابك/مستأجرك.",
    disabled_title: "الوكيل معطّل",
    disabled_body: "رفضت الخلفية هذا التشغيل: الوكيل معطّل حاليًا. فعّله أولًا ثم أعد التشغيل.",
    conflict_title: "تعارض في الاسم",
    conflict_body: "يوجد ملف بالاسم نفسه لحسابك (دون حساسية لحالة الأحرف). اختر اسمًا آخر.",
    unsupported_title: "غير مدعوم في هذا العميل",
    unsupported_body: "هذا العميل لا يدعم واجهة الوكلاء.",
    storage_title: "التخزين غير متاح",
    storage_body: "تخزين البوابة غير متاح مؤقتًا؛ أعد المحاولة لاحقًا.",
    other_title: "فشل الإجراء",
    other_body: "لم يكتمل الطلب (شبكة أو مهلة أو استجابة غير صالحة)؛ أعد المحاولة لاحقًا.",
    problem_name_required: "أدخل الاسم.",
    problem_name_too_long: "الاسم حتى 100 حرف.",
    problem_description_too_long: "الوصف حتى 1000 حرف.",
    problem_instructions_required: "أدخل تعليمات النظام.",
    problem_instructions_too_long: "التعليمات حتى 16 كيلوبايت (UTF-8).",
    problem_model_too_long: "مرجع النموذج حتى 200 حرف.",
    problem_too_many_tools: "يمكن حفظ 32 اسم أداة كحد أقصى.",
    problem_tool_too_long: "اسم الأداة حتى 100 حرف.",
    problem_nul: "لا يجوز أن يحتوي المحتوى على حرف NUL.",
};

fn agents_text(lang: Lang) -> &'static AgentsText {
    match lang {
        Lang::ZhCn => &AGENTS_TEXT_ZH,
        Lang::EnUs => &AGENTS_TEXT_EN,
        Lang::Ar => &AGENTS_TEXT_AR,
    }
}

fn failure_copy(text: &AgentsText, failure: AgentFailure) -> (&'static str, &'static str) {
    match failure {
        AgentFailure::Unauthenticated => (text.auth_title, text.auth_body),
        AgentFailure::Forbidden => (text.forbidden_title, text.forbidden_body),
        AgentFailure::InvalidInput => (text.invalid_title, text.invalid_body),
        AgentFailure::NotFound => (text.not_found_title, text.not_found_body),
        AgentFailure::Disabled => (text.disabled_title, text.disabled_body),
        AgentFailure::Conflict => (text.conflict_title, text.conflict_body),
        AgentFailure::Unsupported => (text.unsupported_title, text.unsupported_body),
        AgentFailure::Storage => (text.storage_title, text.storage_body),
        AgentFailure::Other => (text.other_title, text.other_body),
    }
}

fn failure_icon(failure: AgentFailure) -> IconKind {
    match failure {
        AgentFailure::Unauthenticated => IconKind::User,
        AgentFailure::Forbidden => IconKind::EyeOff,
        AgentFailure::InvalidInput => IconKind::CircleAlert,
        AgentFailure::NotFound => IconKind::Search,
        AgentFailure::Disabled => IconKind::Zap,
        AgentFailure::Conflict => IconKind::TriangleAlert,
        AgentFailure::Unsupported => IconKind::CircleHelp,
        AgentFailure::Storage => IconKind::Database,
        AgentFailure::Other => IconKind::CircleX,
    }
}

fn problem_text(text: &AgentsText, problem: AgentDraftProblem) -> &'static str {
    match problem {
        AgentDraftProblem::NameRequired => text.problem_name_required,
        AgentDraftProblem::NameTooLong => text.problem_name_too_long,
        AgentDraftProblem::DescriptionTooLong => text.problem_description_too_long,
        AgentDraftProblem::InstructionsRequired => text.problem_instructions_required,
        AgentDraftProblem::InstructionsTooLong => text.problem_instructions_too_long,
        AgentDraftProblem::ModelTooLong => text.problem_model_too_long,
        AgentDraftProblem::TooManyTools => text.problem_too_many_tools,
        AgentDraftProblem::ToolTooLong => text.problem_tool_too_long,
        AgentDraftProblem::Nul => text.problem_nul,
    }
}

fn run_problem_text(text: &AgentsText, problem: AgentsRunProblem) -> &'static str {
    match problem {
        AgentsRunProblem::Empty => text.run_problem_empty,
        AgentsRunProblem::TooLong => text.run_problem_too_long,
        AgentsRunProblem::Nul => text.run_problem_nul,
    }
}

fn turn_status_text(text: &AgentsText, status: &str) -> &'static str {
    match status {
        "completed" => text.run_turn_status_completed,
        "failed" => text.run_turn_status_failed,
        "cancelled" => text.run_turn_status_cancelled,
        _ => text.run_turn_status_other,
    }
}

/// 行内文本预览：按字符截断并加省略号；不改变存储内容。
fn preview_text(raw: &str, max_chars: usize) -> String {
    let mut preview: String = raw.chars().take(max_chars).collect::<String>();
    if raw.chars().count() > max_chars {
        preview.push('…');
    }
    preview
}

/// 真实运行结果块：只呈现后端返回的 `AgentRunResult`（状态、消息、token、错误与会话 id），
/// 不生成历史列表、不补写任何内容。
fn run_result_block(
    palette: DshPalette,
    text: &AgentsText,
    run: &AgentRunResult,
    cx: &App,
) -> AnyElement {
    let status = turn_status_text(text, &run.turn.status);
    let meta = format!(
        "{}: {} · {}: {} · {}: {} / {}",
        text.run_result_session,
        run.session_id,
        text.run_result_agent,
        run.agent_name,
        text.run_result_tokens,
        run.turn.input_tokens,
        run.turn.output_tokens,
    );
    let messages: Vec<AnyElement> = run
        .turn
        .messages
        .iter()
        .map(|message| {
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(4.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(DSH_RADIUS_LG))
                .border(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_1))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(message.role.clone()),
                    DSH_TYPE_MICRO,
                ))
                .child(apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary))
                        .child(message.content.clone()),
                    DSH_TYPE_SMALL,
                ))
                .into_any_element()
        })
        .collect();
    let output: AnyElement = if messages.is_empty() {
        apply_type(
            div()
                .whitespace_normal()
                .text_color(color(palette.label.secondary))
                .child(text.run_result_no_output),
            DSH_TYPE_SMALL,
        )
        .into_any_element()
    } else {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .children(messages)
            .into_any_element()
    };
    div()
        .id("agents-run-result")
        .accessibility_id("agents-run-result")
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(DSH_RADIUS_LG))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.base))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.primary))
                        .child(text.run_result_title),
                    DSH_TYPE_CONTROL_STRONG,
                ))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.secondary))
                        .child(format!("{}: {}", text.run_result_status, status)),
                    DSH_TYPE_MICRO,
                )),
        )
        .child(apply_type(
            div()
                .whitespace_normal()
                .text_color(color(palette.label.secondary))
                .child(meta),
            DSH_TYPE_MICRO,
        ))
        .child(output)
        .when_some(run.turn.error.as_deref(), |this, error| {
            this.child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.accessible.error))
                    .child(format!("{}: {}", text.run_turn_error, error)),
                DSH_TYPE_SMALL,
            ))
        })
        .child(apply_type(
            div()
                .whitespace_normal()
                .text_color(color(palette.label.tertiary))
                .child(text.run_view_session_note),
            DSH_TYPE_MICRO,
        ))
        .into_any_element()
}

// ---------------------------------------------------------------------------------------------
// 事件与控制器
// ---------------------------------------------------------------------------------------------

/// 页面发往宿主的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsEvent {
    /// 任一请求收到 401 或客户端确认未认证；Shell 应切到登录流程。
    Unauthenticated,
    /// 一次真实 one-shot 已被控制器接受并返回了非空会话 id；Shell 应重新读取会话列表。
    ///
    /// 事件只表示“服务端已经产生真实会话”，不携带/不预置本地 `SessionSummary`；新会话
    /// 只能由 Shell 自己调用 `GET /v1/sessions` 后出现。
    SessionCreated,
}

/// 列表加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentsLoad {
    /// 尚未加载。
    #[default]
    Idle,
    /// 正在加载第一页（若已有条目，渲染会保留旧条目并显示刷新提示）。
    Loading,
    /// 第一页已就绪（空 / 非空都算成功）。
    Ready,
    /// 第一页加载失败；失败原因用于渲染真实错误。
    Failed(AgentFailure),
}

/// 打开运行面板时固定的运行目标（Profile id + 名称）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsRunTarget {
    /// Profile id。
    pub id: String,
    /// Profile 名称（运行结果/面板标题展示用）。
    pub name: String,
}

/// 真实 one-shot 运行的阶段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AgentsRunPhase {
    /// 尚未提交（或已收起运行面板）。
    #[default]
    Idle,
    /// 同步请求进行中；提交按钮与其它写操作被禁用。
    Running,
    /// 真实回合结束；携带后端返回的新会话与回合结果。
    Completed(AgentRunResult),
    /// 请求被后端 / 客户端拒绝或失败（含未认证、停用、404、403、5xx 等）。
    Failed(AgentFailure),
}

/// 一次控制器结果应用后的观察结果（供页面与测试判断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentsApplied {
    /// 结果属于当前 generation / epoch，已被消费。
    pub accepted: bool,
    /// 请求成功且控制器状态已反映服务端结果。
    pub succeeded: bool,
    /// 需要转发给宿主的事件（未认证，或 one-shot 已产生真实会话）。
    pub event: Option<AgentsEvent>,
}

impl AgentsApplied {
    fn stale() -> Self {
        Self::default()
    }

    fn apply(succeeded: bool, failure: Option<AgentFailure>) -> Self {
        Self {
            accepted: true,
            succeeded,
            event: failure
                .filter(|failure| *failure == AgentFailure::Unauthenticated)
                .map(|_| AgentsEvent::Unauthenticated),
        }
    }
}

/// 页面控制器：无 GPUI 依赖，可在无窗口环境测试。
///
/// 所有列表结果必须带 [`AgentsController::begin_refresh`] / `begin_load_more` 返回的
/// generation；过期响应会被忽略。写操作使用 [`AgentsController::begin_save`] 等返回的
/// epoch，过期结果同样被忽略，避免旧响应覆盖新状态。
pub struct AgentsController {
    source: Arc<dyn AgentDataSource>,
    phase: AgentsLoad,
    items: Vec<AgentProfile>,
    total: u64,
    loading_more: bool,
    load_more_error: Option<AgentFailure>,
    generation: u64,
    filter: Option<bool>,
    search: String,
    form_open: bool,
    editing_id: Option<String>,
    draft_problem: Option<AgentDraftProblem>,
    saving: bool,
    toggling_id: Option<String>,
    deleting_id: Option<String>,
    pending_delete: Option<String>,
    mutation_epoch: u64,
    mutation_error: Option<AgentFailure>,
    run_target: Option<AgentsRunTarget>,
    run_phase: AgentsRunPhase,
    run_problem: Option<AgentsRunProblem>,
    run_epoch: u64,
}

impl AgentsController {
    /// 用数据源创建控制器；初始为 [`AgentsLoad::Idle`]。
    pub fn new(source: Arc<dyn AgentDataSource>) -> Self {
        Self {
            source,
            phase: AgentsLoad::Idle,
            items: Vec::new(),
            total: 0,
            loading_more: false,
            load_more_error: None,
            generation: 0,
            filter: None,
            search: String::new(),
            form_open: false,
            editing_id: None,
            draft_problem: None,
            saving: false,
            toggling_id: None,
            deleting_id: None,
            pending_delete: None,
            mutation_epoch: 0,
            mutation_error: None,
            run_target: None,
            run_phase: AgentsRunPhase::Idle,
            run_problem: None,
            run_epoch: 0,
        }
    }

    /// 底层数据源。
    pub fn source(&self) -> &Arc<dyn AgentDataSource> {
        &self.source
    }

    /// 第一页加载状态。
    pub fn phase(&self) -> AgentsLoad {
        self.phase
    }

    /// 当前已加载的条目（按网关顺序）。
    pub fn items(&self) -> &[AgentProfile] {
        &self.items
    }

    /// 满足当前筛选条件的服务端总数。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        (self.items.len() as u64) < self.total
    }

    /// 是否正在加载下一页。
    pub fn loading_more(&self) -> bool {
        self.loading_more
    }

    /// 加载下一页失败的原因。
    pub fn load_more_error(&self) -> Option<AgentFailure> {
        self.load_more_error
    }

    /// 当前启用状态筛选：`None` 全部、`Some(true)` 已启用、`Some(false)` 已停用。
    pub fn filter(&self) -> Option<bool> {
        self.filter
    }

    /// 当前生效的关键词检索串（已 trim，最多 200 字符）。
    pub fn search(&self) -> &str {
        &self.search
    }

    /// 当前是否有任何生效的筛选 / 搜索条件。
    pub fn has_active_filters(&self) -> bool {
        self.filter.is_some() || !self.search.is_empty()
    }

    /// 编辑器是否打开。
    pub fn form_open(&self) -> bool {
        self.form_open
    }

    /// 正在编辑的条目 id；新建时为 `None`。
    pub fn editing_id(&self) -> Option<&str> {
        self.editing_id.as_deref()
    }

    /// 编辑器本地校验问题。
    pub fn draft_problem(&self) -> Option<AgentDraftProblem> {
        self.draft_problem
    }

    /// 是否正在保存。
    pub fn saving(&self) -> bool {
        self.saving
    }

    /// 正在启停的条目 id。
    pub fn toggling_id(&self) -> Option<&str> {
        self.toggling_id.as_deref()
    }

    /// 正在删除的条目 id。
    pub fn deleting_id(&self) -> Option<&str> {
        self.deleting_id.as_deref()
    }

    /// 等待第二次点击确认删除的条目 id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.pending_delete.as_deref()
    }

    /// 最近一次写操作失败的原因（在编辑器或列表上方显示）。
    pub fn mutation_error(&self) -> Option<AgentFailure> {
        self.mutation_error
    }

    /// 是否有写操作正在进行。
    pub fn is_mutating(&self) -> bool {
        self.saving || self.toggling_id.is_some() || self.deleting_id.is_some()
    }

    /// 是否有一次真实运行正在等待后端。
    pub fn is_running(&self) -> bool {
        self.run_phase == AgentsRunPhase::Running
    }

    /// 是否有写操作或运行正在进行（用于禁用互斥的 UI 动作与控制器入口）。
    pub fn is_busy(&self) -> bool {
        self.is_mutating() || self.is_running()
    }

    /// 当前运行面板目标；`None` 表示运行面板未打开。
    pub fn run_target(&self) -> Option<&AgentsRunTarget> {
        self.run_target.as_ref()
    }

    /// 当前运行阶段。
    pub fn run_phase(&self) -> &AgentsRunPhase {
        &self.run_phase
    }

    /// 本地运行消息校验问题。
    pub fn run_problem(&self) -> Option<AgentsRunProblem> {
        self.run_problem
    }

    /// 设置启用状态筛选（下一次 [`Self::begin_refresh`] 生效）。
    pub fn set_filter(&mut self, filter: Option<bool>) {
        self.filter = filter;
    }

    /// 设置关键词检索串（trim；空串表示不过滤；超长按字符截断到 200）。
    pub fn set_search(&mut self, raw: &str) {
        self.search = raw
            .trim()
            .chars()
            .take(AGENT_SEARCH_MAX_CHARS)
            .collect::<String>();
    }

    /// 清除全部筛选与搜索。
    pub fn clear_filters(&mut self) {
        self.filter = None;
        self.search.clear();
    }

    /// 构造当前筛选 / 搜索下的一页查询。
    pub fn query(&self, offset: u32) -> AgentQuery {
        AgentQuery {
            search: (!self.search.is_empty()).then(|| self.search.clone()),
            enabled: self.filter,
            limit: AGENTS_PAGE_LIMIT,
            offset,
        }
    }

    /// 开始加载第一页：递增 generation、进入 `Loading`、取消失效的加载更多 / 删除确认。
    pub fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.phase = AgentsLoad::Loading;
        self.loading_more = false;
        self.load_more_error = None;
        self.pending_delete = None;
        self.mutation_error = None;
        self.generation
    }

    /// 开始加载下一页；仅在 `Ready` 且还有更多条目时返回 `(generation, offset)`。
    pub fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if self.phase != AgentsLoad::Ready || self.loading_more || !self.has_more() {
            return None;
        }
        self.loading_more = true;
        self.load_more_error = None;
        Some((self.generation, self.items.len() as u32))
    }

    /// 应用列表结果：`offset == 0` 是刷新，其余是加载更多。过期 generation 被忽略。
    pub fn apply_list(
        &mut self,
        generation: u64,
        offset: u32,
        result: Result<AgentPage, AgentFailure>,
    ) -> AgentsApplied {
        if generation != self.generation {
            return AgentsApplied::stale();
        }
        if offset == 0 {
            self.loading_more = false;
            self.load_more_error = None;
            return match result {
                Ok(page) => {
                    self.items = page.items;
                    self.total = page.total;
                    self.phase = AgentsLoad::Ready;
                    AgentsApplied::apply(true, None)
                }
                Err(failure) => {
                    self.items.clear();
                    self.total = 0;
                    self.phase = AgentsLoad::Failed(failure);
                    AgentsApplied::apply(false, Some(failure))
                }
            };
        }
        self.loading_more = false;
        match result {
            Ok(page) => {
                for item in page.items {
                    if !self.items.iter().any(|existing| existing.id == item.id) {
                        self.items.push(item);
                    }
                }
                self.total = page.total;
                self.load_more_error = None;
                AgentsApplied::apply(true, None)
            }
            Err(failure) => {
                self.load_more_error = Some(failure);
                AgentsApplied::apply(false, Some(failure))
            }
        }
    }

    /// 打开“新建”编辑器并重置草稿状态。
    pub fn open_create(&mut self) -> bool {
        if self.is_busy() {
            return false;
        }
        self.clear_run_panel();
        self.form_open = true;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 打开一条现有 Agent 的编辑器。
    pub fn open_edit(&mut self, item: &AgentProfile) -> bool {
        if self.is_busy() {
            return false;
        }
        self.clear_run_panel();
        self.form_open = true;
        self.editing_id = Some(item.id.clone());
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 关闭编辑器（保存中时忽略）。
    pub fn close_form(&mut self) {
        if self.saving {
            return;
        }
        self.form_open = false;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
    }

    /// 设置本地草稿校验问题。
    pub fn set_draft_problem(&mut self, problem: Option<AgentDraftProblem>) {
        self.draft_problem = problem;
    }

    /// 开始保存；有其它写操作进行中时返回 `None`。
    pub fn begin_save(&mut self) -> Option<u64> {
        if self.is_busy() {
            return None;
        }
        self.saving = true;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用保存结果。过期 epoch 被忽略。
    ///
    /// 成功：更新或插入条目并关闭编辑器（调用方随后刷新第一页以恢复服务端排序 / 筛选）；
    /// 失败：保留表单与草稿、记录错误；未认证时同时返回事件。
    pub fn apply_save(
        &mut self,
        epoch: u64,
        result: Result<AgentProfile, AgentFailure>,
    ) -> AgentsApplied {
        if epoch != self.mutation_epoch {
            return AgentsApplied::stale();
        }
        self.saving = false;
        match result {
            Ok(agent) => {
                let was_edit = self.editing_id.take().is_some();
                if let Some(position) = self.items.iter().position(|item| item.id == agent.id) {
                    self.items[position] = agent;
                } else {
                    self.items.insert(0, agent);
                    if !was_edit {
                        self.total = self.total.saturating_add(1);
                    }
                }
                self.form_open = false;
                self.draft_problem = None;
                self.mutation_error = None;
                AgentsApplied::apply(true, None)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                AgentsApplied::apply(false, Some(failure))
            }
        }
    }

    /// 开始启停；有其它写操作进行中时返回 `None`。
    pub fn begin_toggle(&mut self, id: &str) -> Option<u64> {
        if self.is_busy() {
            return None;
        }
        self.toggling_id = Some(id.to_owned());
        self.pending_delete = None;
        self.mutation_error = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用启停结果。失败时保留条目原有的真实状态并记录错误。
    pub fn apply_toggle(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<AgentProfile, AgentFailure>,
    ) -> AgentsApplied {
        if epoch != self.mutation_epoch {
            return AgentsApplied::stale();
        }
        self.toggling_id = None;
        match result {
            Ok(agent) if agent.id == id => {
                if let Some(position) = self.items.iter().position(|item| item.id == id) {
                    self.items[position] = agent;
                }
                self.mutation_error = None;
                AgentsApplied::apply(true, None)
            }
            Ok(_) => {
                // 服务端返回了别的记录：视为不一致，不应用它。
                let failure = AgentFailure::Other;
                self.mutation_error = Some(failure);
                AgentsApplied::apply(false, Some(failure))
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                AgentsApplied::apply(false, Some(failure))
            }
        }
    }

    /// 处理删除点击：第一次只进入“确认删除”状态并返回 `false`；同一 id 第二次点击返回 `true`。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if self.is_busy() {
            return false;
        }
        if self.pending_delete.as_deref() == Some(id) {
            return true;
        }
        self.pending_delete = Some(id.to_owned());
        self.mutation_error = None;
        false
    }

    /// 开始删除（通常在第二次确认点击后调用）。
    pub fn begin_delete(&mut self, id: &str) -> Option<u64> {
        if self.is_busy() {
            return None;
        }
        self.deleting_id = Some(id.to_owned());
        self.pending_delete = None;
        self.mutation_error = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用删除结果。失败时保留条目并记录错误。
    pub fn apply_delete(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<(), AgentFailure>,
    ) -> AgentsApplied {
        if epoch != self.mutation_epoch {
            return AgentsApplied::stale();
        }
        self.deleting_id = None;
        match result {
            Ok(()) => {
                self.items.retain(|item| item.id != id);
                self.total = self.total.saturating_sub(1);
                self.mutation_error = None;
                AgentsApplied::apply(true, None)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                AgentsApplied::apply(false, Some(failure))
            }
        }
    }

    /// 清空运行面板状态（不改变 `run_epoch`，让在途响应继续按 epoch 失效）。
    fn clear_run_panel(&mut self) {
        self.run_target = None;
        self.run_phase = AgentsRunPhase::Idle;
        self.run_problem = None;
    }

    /// 打开某个 Agent 的运行面板。
    ///
    /// 只接受已启用的 Profile；有写操作 / 运行进行中时返回 `false`。打开另一个 Profile 会清空
    /// 上一次运行结果；同一个 Profile 保留已有结果。打开运行面板会关闭编辑器（未保存草稿丢弃，
    /// 与用户显式切换动作一致）。
    pub fn open_run(&mut self, item: &AgentProfile) -> bool {
        if !item.enabled || self.is_busy() {
            return false;
        }
        self.form_open = false;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        self.run_problem = None;
        let same_target = self
            .run_target
            .as_ref()
            .is_some_and(|target| target.id == item.id);
        if !same_target {
            self.run_phase = AgentsRunPhase::Idle;
        }
        self.run_target = Some(AgentsRunTarget {
            id: item.id.clone(),
            name: item.name.clone(),
        });
        true
    }

    /// 收起运行面板；运行进行中时忽略（避免丢失在途结果）。不清空运行消息输入框（页面负责）。
    pub fn close_run(&mut self) {
        if self.is_running() {
            return;
        }
        self.clear_run_panel();
    }

    /// 设置本地运行消息校验问题。
    pub fn set_run_problem(&mut self, problem: Option<AgentsRunProblem>) {
        self.run_problem = problem;
    }

    /// 开始一次真实运行；没有打开运行面板、正在运行或有写操作进行中时返回 `None`。
    ///
    /// 返回 `(run_epoch, agent_id)`；调用方必须在 `apply_run` 中带回相同 epoch 与 id。
    /// 提交前必须已用 [`validate_run_message`] 校验消息（控制器不保存消息正文）。
    pub fn begin_run(&mut self) -> Option<(u64, String)> {
        if self.is_busy() {
            return None;
        }
        let target = self.run_target.clone()?;
        self.run_problem = None;
        self.run_phase = AgentsRunPhase::Running;
        self.run_epoch = self.run_epoch.wrapping_add(1);
        Some((self.run_epoch, target.id))
    }

    /// 收回一次运行结果；过期 epoch、目标已变更或返回的 agent id 不一致时不应用。
    ///
    /// `Ok` 且 `agent_id` 匹配：进入 [`AgentsRunPhase::Completed`]；若返回了非空
    /// `session_id`，同时给出 [`AgentsEvent::SessionCreated`] 供 Shell 真实刷新会话列表。
    /// `Err`：进入 [`AgentsRunPhase::Failed`] 并保留运行面板，401 同时返回
    /// [`AgentsEvent::Unauthenticated`]。
    pub fn apply_run(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<AgentRunResult, AgentFailure>,
    ) -> AgentsApplied {
        if epoch != self.run_epoch
            || self.run_target.as_ref().map(|target| target.id.as_str()) != Some(id)
        {
            return AgentsApplied::stale();
        }
        match result {
            Ok(run) if run.agent_id == id => {
                let created = !run.session_id.trim().is_empty();
                self.run_phase = AgentsRunPhase::Completed(run);
                AgentsApplied {
                    accepted: true,
                    succeeded: true,
                    event: created.then_some(AgentsEvent::SessionCreated),
                }
            }
            Ok(_) => {
                // 服务端返回了别的 Agent：视为不一致，不展示为本次运行结果。
                let failure = AgentFailure::Other;
                self.run_phase = AgentsRunPhase::Failed(failure);
                AgentsApplied::apply(false, Some(failure))
            }
            Err(failure) => {
                self.run_phase = AgentsRunPhase::Failed(failure);
                AgentsApplied::apply(false, Some(failure))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GPUI 页面
// ---------------------------------------------------------------------------------------------

/// Agents 页面实体。宿主（Shell）用 `cx.new(|_| AgentsPage::new(client, theme, lang))` 创建。
pub struct AgentsPage {
    controller: AgentsController,
    theme: DshTheme,
    lang: Lang,
    search_input: Option<Entity<InputState>>,
    name_input: Option<Entity<InputState>>,
    description_input: Option<Entity<InputState>>,
    model_input: Option<Entity<InputState>>,
    tools_input: Option<Entity<InputState>>,
    instructions_input: Option<Entity<TextareaState>>,
    run_input: Option<Entity<TextareaState>>,
    input_lang: Option<Lang>,
    _search_subscription: Option<Subscription>,
    _tools_subscription: Option<Subscription>,
}

impl EventEmitter<AgentsEvent> for AgentsPage {}

impl AgentsPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::from_source(Arc::new(ClientAgentDataSource::new(client)), theme, lang)
    }

    /// 用任意 [`AgentDataSource`] 创建页面（测试 / 宿主注入用）。
    pub fn from_source(source: Arc<dyn AgentDataSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: AgentsController::new(source),
            theme,
            lang,
            search_input: None,
            name_input: None,
            description_input: None,
            model_input: None,
            tools_input: None,
            instructions_input: None,
            run_input: None,
            input_lang: None,
            _search_subscription: None,
            _tools_subscription: None,
        }
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 设置 DSH 主题（宿主主题切换时调用）。
    pub fn set_theme(&mut self, theme: DshTheme) -> bool {
        if self.theme.name == theme.name && self.theme.palette == theme.palette {
            return false;
        }
        self.theme = theme;
        true
    }

    /// 按主题名设置（与 `AppShell` 的主题枚举配套）。
    pub fn set_theme_name(&mut self, theme: ThemeName) -> bool {
        self.set_theme(dsh_theme_for(theme))
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 设置语言；下一次渲染会同步输入框占位符。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 只读控制器（读取真实状态 / 无窗口测试）。
    pub fn controller(&self) -> &AgentsController {
        &self.controller
    }

    /// 尚未开始加载时启动首次加载；已加载 / 加载中 / 失败后调用为空操作。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.controller.phase() == AgentsLoad::Idle {
            self.start_refresh(cx);
        }
    }

    /// 强制重新加载当前筛选 / 搜索下的第一页。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let generation = self.controller.begin_refresh();
        let query = self.controller.query(0);
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_agents(query)
                .await
                .map_err(|error| AgentFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_list(generation, 0, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_more(&mut self, cx: &mut Context<Self>) {
        let Some((generation, offset)) = self.controller.begin_load_more() else {
            return;
        };
        let query = self.controller.query(offset);
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_agents(query)
                .await
                .map_err(|error| AgentFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_list(generation, offset, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_save(&mut self, id: Option<String>, request: SaveRequest, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_save() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match (id, request) {
                (None, SaveRequest::Create(request)) => source
                    .create_agent(request)
                    .await
                    .map_err(|error| AgentFailure::from_client_error(&error)),
                (Some(id), SaveRequest::Update(request)) => source
                    .update_agent(id, request)
                    .await
                    .map_err(|error| AgentFailure::from_client_error(&error)),
                // 表单状态与请求类型不匹配：不发送任何请求，按失败处理。
                _ => Err(AgentFailure::Other),
            };
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_save(epoch, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                if applied.succeeded {
                    // 保存成功：按服务端真实顺序与当前筛选重新加载第一页。
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_toggle(&mut self, id: String, enable: bool, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_toggle(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .set_agent_enabled(id.clone(), enable)
                .await
                .map_err(|error| AgentFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_toggle(epoch, &id, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                if applied.succeeded {
                    // 启停成功后按当前筛选重新加载第一页，避免已停用项留在“已启用”筛选里。
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_delete(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_delete(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .delete_agent(id.clone())
                .await
                .map_err(|error| AgentFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_delete(epoch, &id, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 提交一次真实同步 one-shot 运行；重复提交由 `begin_run` 拒绝。
    fn start_run(&mut self, message: String, cx: &mut Context<Self>) {
        let Some((epoch, id)) = self.controller.begin_run() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .run_agent(id.clone(), message)
                .await
                .map_err(|error| AgentFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let applied = page.controller.apply_run(epoch, &id, result);
                if let Some(event) = applied.event {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = agents_text(self.lang);
        if self.search_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.search_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut AgentsPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self.search_input = Some(input);
            self._search_subscription = Some(subscription);
        }
        if self.name_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(text.name_placeholder));
            self.name_input = Some(input);
        }
        if self.description_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.description_placeholder));
            self.description_input = Some(input);
        }
        if self.model_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.model_placeholder));
            self.model_input = Some(input);
        }
        if self.tools_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.tools_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut AgentsPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_from_editor(cx);
                    }
                },
            );
            self.tools_input = Some(input);
            self._tools_subscription = Some(subscription);
        }
        if self.instructions_input.is_none() {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(text.instructions_placeholder)
                    .auto_grow(4, 12)
            });
            self.instructions_input = Some(input);
        }
        if self.run_input.is_none() {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(text.run_message_placeholder)
                    .auto_grow(3, 8)
            });
            self.run_input = Some(input);
        }
        if self.input_lang != Some(self.lang) {
            let text = agents_text(self.lang);
            if let Some(input) = &self.search_input {
                let placeholder = text.search_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.name_input {
                let placeholder = text.name_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.description_input {
                let placeholder = text.description_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.model_input {
                let placeholder = text.model_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.tools_input {
                let placeholder = text.tools_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.instructions_input {
                let placeholder = text.instructions_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.run_input {
                let placeholder = text.run_message_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            self.input_lang = Some(self.lang);
        }
    }

    fn search_text(&self, cx: &App) -> String {
        self.search_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn name_text(&self, cx: &App) -> String {
        self.name_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn description_text(&self, cx: &App) -> String {
        self.description_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn model_text(&self, cx: &App) -> String {
        self.model_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn tools_text(&self, cx: &App) -> String {
        self.tools_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn instructions_text(&self, cx: &App) -> String {
        self.instructions_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn run_message_text(&self, cx: &App) -> String {
        self.run_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn set_search_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.search_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_name_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.name_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_description_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.description_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_model_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.model_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_tools_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.tools_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_instructions_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.instructions_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_run_message_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.run_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn clear_editor_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_name_value("", window, cx);
        self.set_description_value("", window, cx);
        self.set_instructions_value("", window, cx);
        self.set_model_value("", window, cx);
        self.set_tools_value("", window, cx);
    }

    fn fill_editor(&self, item: &AgentProfile, window: &mut Window, cx: &mut Context<Self>) {
        self.set_name_value(&item.name, window, cx);
        self.set_description_value(&item.description, window, cx);
        self.set_instructions_value(&item.instructions, window, cx);
        self.set_model_value(item.model.as_deref().unwrap_or(""), window, cx);
        self.set_tools_value(&item.tools.join(", "), window, cx);
    }

    // ------------------------------------------------------------------ 动作

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let text = self.search_text(cx);
        self.controller.set_search(&text);
        self.start_refresh(cx);
    }

    fn save_from_editor(&mut self, cx: &mut Context<Self>) {
        let built = validate_agent_draft(
            &self.name_text(cx),
            &self.description_text(cx),
            &self.instructions_text(cx),
            &self.model_text(cx),
            &self.tools_text(cx),
        );
        match built {
            Ok(draft) => {
                self.controller.set_draft_problem(None);
                match self.controller.editing_id().map(str::to_owned) {
                    Some(id) => {
                        let request = SaveRequest::Update(update_request_from_draft(&draft));
                        self.start_save(Some(id), request, cx);
                    }
                    None => {
                        let request = SaveRequest::Create(create_request_from_draft(&draft));
                        self.start_save(None, request, cx);
                    }
                }
                cx.notify();
            }
            Err(problem) => {
                self.controller.set_draft_problem(Some(problem));
                cx.notify();
            }
        }
    }

    /// 校验并提交一次真实运行；本地校验失败只设置运行问题，不调用客户端。
    fn submit_run(&mut self, cx: &mut Context<Self>) {
        let raw = self.run_message_text(cx);
        match validate_run_message(&raw) {
            Ok(message) => {
                self.controller.set_run_problem(None);
                self.start_run(message, cx);
                cx.notify();
            }
            Err(problem) => {
                self.controller.set_run_problem(Some(problem));
                cx.notify();
            }
        }
    }

    fn on_new_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.open_create() {
            self.clear_editor_inputs(window, cx);
            cx.notify();
        }
    }

    fn on_edit_click(&mut self, item: AgentProfile, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.open_edit(&item) {
            self.fill_editor(&item, window, cx);
            cx.notify();
        }
    }

    fn on_cancel_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_form();
        self.clear_editor_inputs(window, cx);
        cx.notify();
    }

    fn on_save_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.save_from_editor(cx);
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_search(cx);
    }

    fn on_clear_search_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.set_search("");
        self.start_refresh(cx);
    }

    fn on_clear_filters_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.clear_filters();
        self.start_refresh(cx);
    }

    fn on_filter_click(&mut self, filter: Option<bool>, cx: &mut Context<Self>) {
        self.controller.set_filter(filter);
        self.start_refresh(cx);
    }

    fn on_toggle_click(
        &mut self,
        id: String,
        enable: bool,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_toggle(id, enable, cx);
    }

    fn on_delete_click(
        &mut self,
        id: String,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.request_delete(&id) {
            self.start_delete(id, cx);
        }
        cx.notify();
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    fn on_run_click(&mut self, item: AgentProfile, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.open_run(&item) {
            self.set_run_message_value("", window, cx);
            cx.notify();
        }
    }

    fn on_run_submit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.submit_run(cx);
    }

    fn on_run_close_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_run();
        if self.controller.run_target().is_none() {
            self.set_run_message_value("", window, cx);
        }
        cx.notify();
    }

    // ------------------------------------------------------------------ 渲染

    fn render_header(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = agents_text(lang);
        let can_new = !self.controller.is_busy() && !self.controller.form_open();
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(12.0))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .size(px(36.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::Bot)
                            .size(18.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(apply_type(
                        div()
                            .text_color(color(palette.label.primary))
                            .child(text.title),
                        DSH_TYPE_TITLE_M,
                    ))
                    .child(apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary))
                            .child(text.subtitle),
                        DSH_TYPE_SMALL,
                    )),
            )
            .child(
                Button::primary("agents-new", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Plus)
                    .label(text.new_agent)
                    .disabled(!can_new)
                    .accessibility_id("agents.new")
                    .on_click(cx.listener(Self::on_new_click)),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn chip(
        id: &'static str,
        key: String,
        label: impl Into<SharedString>,
        selected: bool,
        disabled: bool,
        palette: DshPalette,
        focus: FocusHandle,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let label = label.into();
        let bg = if selected {
            palette.interactive.selected_fill
        } else {
            palette.bg.base
        };
        let border = if selected {
            palette.border.selected
        } else {
            palette.border.l2
        };
        let text_color = if disabled {
            palette.label.tertiary
        } else if selected {
            palette.label.primary
        } else {
            palette.label.secondary
        };
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&focus)
            .aria_label(label.clone())
            .accessibility_id(key)
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(border))
            .bg(color(bg))
            .when(!disabled, |this| {
                this.cursor_pointer()
                    .hover(|style| style.bg(color(palette.interactive.hover)))
                    .on_click(on_click)
            })
            .when(disabled, |this| this.opacity(0.5))
            .child(apply_type(div().text_color(color(text_color)), DSH_TYPE_SMALL).child(label))
            .into_any_element()
    }

    fn render_toolbar(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = agents_text(lang);
        let search_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(text.search_label)
                        .accessibility_id("agents.search"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let all_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_agents_filter_all".into()),
        );
        let enabled_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_agents_filter_enabled".into()),
        );
        let disabled_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_agents_filter_disabled".into()),
        );
        let has_search = !self.controller.search().is_empty();
        let has_active = self.controller.has_active_filters();
        let refreshing = self.controller.phase() == AgentsLoad::Loading;

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(search_slot)
                    .child(
                        Button::outline("agents-search", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Search)
                            .label(text.search_label)
                            .disabled(refreshing)
                            .on_click(cx.listener(Self::on_search_click)),
                    )
                    .when(has_search, |this| {
                        this.child(
                            Button::ghost("agents-clear-search", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::Close)
                                .label(text.clear_search)
                                .disabled(refreshing)
                                .on_click(cx.listener(Self::on_clear_search_click)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .child(Self::chip(
                        "agents-filter-all",
                        "agents.filter.all".to_owned(),
                        text.all,
                        self.controller.filter().is_none(),
                        refreshing,
                        palette,
                        all_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(None, cx)),
                    ))
                    .child(Self::chip(
                        "agents-filter-enabled",
                        "agents.filter.enabled".to_owned(),
                        text.enabled_filter,
                        self.controller.filter() == Some(true),
                        refreshing,
                        palette,
                        enabled_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(Some(true), cx)),
                    ))
                    .child(Self::chip(
                        "agents-filter-disabled",
                        "agents.filter.disabled".to_owned(),
                        text.disabled_filter,
                        self.controller.filter() == Some(false),
                        refreshing,
                        palette,
                        disabled_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(Some(false), cx)),
                    ))
                    .when(has_active, |this| {
                        this.child(
                            Button::ghost("agents-clear-filters", palette)
                                .size(ButtonSize::Sm)
                                .label(text.clear_filters)
                                .disabled(refreshing)
                                .on_click(cx.listener(Self::on_clear_filters_click)),
                        )
                    }),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.limits_hint),
                DSH_TYPE_MICRO,
            ))
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.fields_hint),
                DSH_TYPE_MICRO,
            ))
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.unsupported_note),
                DSH_TYPE_MICRO,
            ))
            .into_any_element()
    }

    fn render_editor(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = agents_text(lang);
        let saving = self.controller.saving();
        let is_edit = self.controller.editing_id().is_some();
        let field = |label: &'static str, input: AnyElement| -> AnyElement {
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(4.0))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.secondary))
                        .child(label),
                    DSH_TYPE_MICRO,
                ))
                .child(input)
                .into_any_element()
        };
        let name_slot: AnyElement = match &self.name_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.name_label)
                .accessibility_id("agents.editor.name")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let description_slot: AnyElement = match &self.description_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.description_label)
                .accessibility_id("agents.editor.description")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let instructions_slot: AnyElement = match &self.instructions_input {
            Some(input) => TextareaField::new(input, palette)
                .min_height(120.0)
                .disabled(saving)
                .aria_label(text.instructions_label)
                .accessibility_id("agents.editor.instructions")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let model_slot: AnyElement = match &self.model_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.model_label)
                .accessibility_id("agents.editor.model")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let tools_slot: AnyElement = match &self.tools_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.tools_label)
                .accessibility_id("agents.editor.tools")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let problem = self
            .controller
            .draft_problem()
            .map(|problem| problem_text(text, problem));
        let mutation_error = self
            .controller
            .mutation_error()
            .filter(|_| self.controller.form_open());
        let inline_error = mutation_error
            .map(|failure| failure_copy(text, failure).1)
            .or(problem);

        div()
            .id("agents-editor")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(apply_type(
                div()
                    .text_color(color(palette.label.primary))
                    .child(if is_edit {
                        text.editor_edit
                    } else {
                        text.editor_new
                    }),
                DSH_TYPE_CONTROL_STRONG,
            ))
            .child(field(text.name_label, name_slot))
            .child(field(text.description_label, description_slot))
            .child(field(text.instructions_label, instructions_slot))
            .child(field(text.model_label, model_slot))
            .child(field(text.tools_label, tools_slot))
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.fields_hint),
                DSH_TYPE_MICRO,
            ))
            .when_some(inline_error, |this, error| {
                this.child(Self::inline_problem(palette, error, cx))
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        Button::primary("agents-save", palette)
                            .size(ButtonSize::Sm)
                            .icon(if saving {
                                IconKind::Spinner
                            } else {
                                IconKind::Check
                            })
                            .label(if saving { text.saving } else { text.save })
                            .disabled(saving)
                            .accessibility_id("agents.editor.save")
                            .on_click(cx.listener(Self::on_save_click)),
                    )
                    .child(
                        Button::outline("agents-cancel", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.cancel)
                            .disabled(saving)
                            .accessibility_id("agents.editor.cancel")
                            .on_click(cx.listener(Self::on_cancel_click)),
                    ),
            )
            .into_any_element()
    }

    fn inline_problem(palette: DshPalette, message: &'static str, cx: &App) -> AnyElement {
        div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(6.0))
            .w_full()
            .min_w_0()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(palette.interactive.hover))
            .child(
                Icon::new(IconKind::CircleAlert)
                    .size(14.0)
                    .color(color(palette.accessible.error)),
            )
            .child(apply_type(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.accessible.error))
                    .child(message),
                DSH_TYPE_SMALL,
            ))
            .into_any_element()
    }

    fn message_block(
        &self,
        palette: DshPalette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: &'static str,
        action: Option<AnyElement>,
    ) -> AnyElement {
        div()
            .v_flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(32.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .size(px(36.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(Icon::new(icon).size(18.0).color(color(icon_color))),
            )
            .child(apply_type(
                div()
                    .text_center()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary))
                    .child(title),
                DSH_TYPE_CONTROL_STRONG,
            ))
            .when(!body.is_empty(), |this| {
                this.child(apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary))
                        .child(body),
                    DSH_TYPE_SMALL,
                ))
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn retry_button(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = agents_text(lang);
        Button::outline("agents-retry", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text.retry)
            .accessibility_id("agents.retry")
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn render_run_panel(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = agents_text(lang);
        let Some(target) = self.controller.run_target() else {
            return div().into_any_element();
        };
        let running = self.controller.is_running();
        let message_slot: AnyElement = match &self.run_input {
            Some(input) => TextareaField::new(input, palette)
                .min_height(84.0)
                .disabled(running)
                .aria_label(text.run_message_label)
                .accessibility_id("agents-run-message")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let phase = self.controller.run_phase();
        let inline_error: Option<&'static str> = self
            .controller
            .run_problem()
            .map(|problem| run_problem_text(text, problem))
            .or_else(|| match phase {
                AgentsRunPhase::Failed(failure) => Some(failure_copy(text, *failure).1),
                _ => None,
            });
        let result_block: Option<AnyElement> = match phase {
            AgentsRunPhase::Completed(run) => Some(run_result_block(palette, text, run, cx)),
            _ => None,
        };
        let title = format!("{}: {}", text.run_title, target.name);

        div()
            .id("agents-run-panel")
            .accessibility_id("agents-run-panel")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div().text_color(color(palette.label.primary)).child(title),
                        DSH_TYPE_CONTROL_STRONG,
                    ))
                    .when(running, |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                    }),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary))
                    .child(text.run_current_provider_note),
                DSH_TYPE_MICRO,
            ))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(apply_type(
                        div()
                            .text_color(color(palette.label.secondary))
                            .child(text.run_message_label),
                        DSH_TYPE_MICRO,
                    ))
                    .child(message_slot),
            )
            .when_some(inline_error, |this, error| {
                this.child(Self::inline_problem(palette, error, cx))
            })
            .when(running, |this| {
                this.child(apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.run_running_body),
                    DSH_TYPE_SMALL,
                ))
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        Button::primary("agents-run-button", palette)
                            .size(ButtonSize::Sm)
                            .icon(if running {
                                IconKind::Spinner
                            } else {
                                IconKind::Play
                            })
                            .label(if running {
                                text.run_running
                            } else {
                                text.run_submit
                            })
                            .disabled(running)
                            .accessibility_id("agents-run-button")
                            .on_click(cx.listener(Self::on_run_submit_click)),
                    )
                    .child(
                        Button::outline("agents-run-close", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.run_close)
                            .disabled(running)
                            .accessibility_id("agents-run-close")
                            .on_click(cx.listener(Self::on_run_close_click)),
                    ),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.run_message_hint),
                DSH_TYPE_MICRO,
            ))
            .when_some(result_block, |this, block| this.child(block))
            .into_any_element()
    }

    fn render_body(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = agents_text(lang);
        let phase = self.controller.phase();
        let items = self.controller.items();
        if matches!(phase, AgentsLoad::Failed(_)) {
            let failure = match phase {
                AgentsLoad::Failed(failure) => failure,
                _ => AgentFailure::Other,
            };
            let (title, body) = failure_copy(text, failure);
            return self.message_block(
                palette,
                failure_icon(failure),
                if failure == AgentFailure::Unauthenticated {
                    palette.label.secondary
                } else {
                    palette.accessible.error
                },
                title,
                body,
                Some(self.retry_button(palette, lang, cx)),
            );
        }
        if items.is_empty() {
            if matches!(phase, AgentsLoad::Idle | AgentsLoad::Loading) {
                return self.loading_block(palette, lang);
            }
            if self.controller.has_active_filters() {
                return self.message_block(
                    palette,
                    IconKind::Search,
                    palette.label.secondary,
                    text.no_results_title,
                    text.no_results_body,
                    Some(
                        Button::outline("agents-empty-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.clear_filters)
                            .on_click(cx.listener(Self::on_clear_filters_click))
                            .into_any_element(),
                    ),
                );
            }
            return self.message_block(
                palette,
                IconKind::Bot,
                palette.label.secondary,
                text.empty_title,
                text.empty_body,
                Some(
                    Button::primary("agents-empty-new", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Plus)
                        .label(text.new_agent)
                        .disabled(self.controller.is_busy() || self.controller.form_open())
                        .on_click(cx.listener(Self::on_new_click))
                        .into_any_element(),
                ),
            );
        }

        let refreshing = phase == AgentsLoad::Loading;
        let mut rows: Vec<AnyElement> = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                rows.push(
                    div()
                        .h(px(DSH_HAIRLINE_WIDTH))
                        .w_full()
                        .bg(color(palette.border.l2))
                        .into_any_element(),
                );
            }
            rows.push(self.agent_row(palette, lang, cx, index, item));
        }
        let load_more_error = self
            .controller
            .load_more_error()
            .map(|failure| failure_copy(text, failure).1);
        let footer: AnyElement = if let Some(error) = load_more_error {
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error))
                        .child(error),
                    DSH_TYPE_SMALL,
                ))
                .child(
                    Button::outline("agents-load-more-retry", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(text.load_more)
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else if self.controller.loading_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(6.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(text.loading_more),
                    DSH_TYPE_MICRO,
                ))
                .into_any_element()
        } else if self.controller.has_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .px(px(8.0))
                .py(px(6.0))
                .child(
                    Button::ghost("agents-load-more", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::ChevronDown)
                        .label(text.load_more)
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else {
            div()
                .px(px(12.0))
                .py(px(8.0))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(text.loaded_all),
                    DSH_TYPE_MICRO,
                ))
                .into_any_element()
        };
        let count_label = format!("{}: {}", text.count_label, self.controller.total());

        div()
            .id("agents-list")
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(color(palette.label.primary))
                            .child(count_label),
                        DSH_TYPE_CONTROL_STRONG,
                    ))
                    .when(refreshing || self.controller.is_busy(), |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                    })
                    .child(
                        IconButton::new("agents-refresh", palette, IconKind::Refresh, text.refresh)
                            .size(ButtonSize::Sm)
                            .disabled(refreshing || self.controller.is_busy())
                            .on_click(cx.listener(Self::on_refresh_click)),
                    ),
            )
            .child(
                div()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .w_full()
                    .bg(color(palette.border.l2)),
            )
            .children(rows)
            .child(
                div()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .w_full()
                    .bg(color(palette.border.l2)),
            )
            .child(footer)
            .into_any_element()
    }

    fn loading_block(&self, palette: DshPalette, lang: Lang) -> AnyElement {
        let text = agents_text(lang);
        self.message_block(
            palette,
            IconKind::Spinner,
            palette.label.tertiary,
            text.loading,
            "",
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn agent_row(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
        index: usize,
        item: &AgentProfile,
    ) -> AnyElement {
        let text = agents_text(lang);
        let toggle_id = item.id.clone();
        let run_item = item.clone();
        let edit_item = item.clone();
        let delete_id = item.id.clone();
        let toggling = self.controller.toggling_id() == Some(item.id.as_str());
        let deleting = self.controller.deleting_id() == Some(item.id.as_str());
        let pending_delete = self.controller.pending_delete() == Some(item.id.as_str());
        let busy = self.controller.is_busy();

        let toggle_button = if toggling {
            Button::ghost(format!("agents-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(text.working)
                .disabled(true)
        } else if item.enabled {
            Button::outline(format!("agents-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Check)
                .label(text.disable)
                .disabled(busy)
                .accessibility_id("agents.toggle")
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_id.clone(), false, event, window, cx);
                }))
        } else {
            Button::outline(format!("agents-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Zap)
                .label(text.enable)
                .disabled(busy)
                .accessibility_id("agents.toggle")
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_id.clone(), true, event, window, cx);
                }))
        };

        let run_button = if item.enabled {
            Button::outline(format!("agents-run-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Play)
                .label(text.run)
                .disabled(busy)
                .accessibility_id(format!("agents.run.{}", item.id))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.on_run_click(run_item.clone(), window, cx);
                }))
        } else {
            Button::ghost(format!("agents-run-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Play)
                .label(text.run)
                .disabled(true)
                .accessibility_id(format!("agents.run.{}", item.id))
                .aria_label(format!("{} — {}", text.run, text.disabled_run_hint))
        };

        let edit_button = IconButton::new(
            format!("agents-edit-{}", item.id),
            palette,
            IconKind::Pen,
            text.edit,
        )
        .size(ButtonSize::Sm)
        .disabled(busy)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.on_edit_click(edit_item.clone(), window, cx);
        }));

        let delete_button = if pending_delete {
            Button::danger(format!("agents-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text.delete_confirm)
                .disabled(busy)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_delete_click(delete_id.clone(), event, window, cx);
                }))
        } else {
            Button::ghost(format!("agents-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(if deleting {
                    IconKind::Spinner
                } else {
                    IconKind::Trash
                })
                .label(if deleting { text.deleting } else { text.delete })
                .disabled(busy)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_delete_click(delete_id.clone(), event, window, cx);
                }))
        };

        let time =
            crate::chat::format_session_time(item.updated_at).unwrap_or_else(|| "—".to_owned());
        let model = item.model.as_deref().unwrap_or(text.no_model);
        let tools_summary = if item.tools.is_empty() {
            text.no_tools.to_owned()
        } else {
            preview_text(&item.tools.join(", "), TOOLS_PREVIEW_CHARS)
        };
        let meta = format!(
            "{}: {} · {}: {} · {}: {} · {}: {} · {} {}",
            text.visibility_label,
            text.visibility_private,
            text.model_label,
            model,
            text.tools_label,
            tools_summary,
            text.updated_label,
            time,
            item.instructions.len(),
            "B",
        );
        let description = if item.description.is_empty() {
            text.no_description
        } else {
            item.description.as_str()
        };
        let preview = preview_text(&item.instructions, INSTRUCTIONS_PREVIEW_CHARS);

        div()
            .id(("agents-row", index))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(12.0))
            .when(deleting, |this| this.bg(color(palette.interactive.hover)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div()
                            .flex_1()
                            .min_w(px(120.0))
                            .truncate()
                            .text_color(color(palette.label.primary))
                            .child(item.name.clone()),
                        DSH_TYPE_CONTROL_STRONG,
                    ))
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(if item.enabled {
                                palette.bg.layer_2
                            } else {
                                palette.bg.base
                            }))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(palette.border.l2))
                            .child(apply_type(
                                div()
                                    .text_color(color(if item.enabled {
                                        palette.label.primary
                                    } else {
                                        palette.label.tertiary
                                    }))
                                    .child(if item.enabled {
                                        text.enabled_pill
                                    } else {
                                        text.disabled_pill
                                    }),
                                DSH_TYPE_MICRO,
                            )),
                    )
                    .child(run_button)
                    .child(toggle_button)
                    .child(edit_button)
                    .child(delete_button),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary))
                    .child(description.to_owned()),
                DSH_TYPE_SMALL,
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(DSH_RADIUS_LG))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.base))
                    .child(apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary))
                            .child(preview),
                        DSH_TYPE_MICRO,
                    )),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(meta),
                DSH_TYPE_MICRO,
            ))
            .when(!item.enabled, |this| {
                this.child(apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.disabled_run_hint),
                    DSH_TYPE_MICRO,
                ))
            })
            .into_any_element()
    }
}

enum SaveRequest {
    Create(CreateAgentRequest),
    Update(UpdateAgentRequest),
}

impl Render for AgentsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);

        let palette = self.theme.palette;
        let lang = self.lang;
        let mutation_error = self
            .controller
            .mutation_error()
            .filter(|_| !self.controller.form_open());
        let header = self.render_header(palette, lang, cx);
        let toolbar = self.render_toolbar(window, palette, lang, cx);
        let editor = self
            .controller
            .form_open()
            .then(|| self.render_editor(palette, lang, cx));
        let run_panel = self
            .controller
            .run_target()
            .is_some()
            .then(|| self.render_run_panel(palette, lang, cx));
        let feedback = mutation_error.map(|failure| {
            let (_, body) = failure_copy(agents_text(lang), failure);
            Self::inline_problem(palette, body, cx)
        });
        let body = self.render_body(palette, lang, cx);

        div()
            .id("agents-page")
            .accessibility_id("agents-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(AGENTS_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(16.0))
                    .px(px(24.0))
                    .pt(px(28.0))
                    .pb(px(40.0))
                    .child(header)
                    .child(toolbar)
                    .when_some(run_panel, |this, run_panel| this.child(run_panel))
                    .when_some(editor, |this, editor| this.child(editor))
                    .when_some(feedback, |this, feedback| this.child(feedback))
                    .child(body),
            )
    }
}

// ---------------------------------------------------------------------------------------------
// 测试（最小 fake，不触网、不创建 GPUI 窗口）
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use chiron_client::{MessageSummary, TransportErrorKind, TurnResult};

    use super::{
        AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES, AGENT_MODEL_MAX_CHARS,
        AGENT_NAME_MAX_CHARS, AGENT_RUN_MESSAGE_MAX_BYTES, AGENT_SEARCH_MAX_CHARS,
        AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT, AGENTS_PAGE_LIMIT, AgentDataSource,
        AgentDraftProblem, AgentFailure, AgentPage, AgentProfile, AgentQuery, AgentRunResult,
        AgentsApplied, AgentsController, AgentsEvent, AgentsFuture, AgentsLoad, AgentsPage,
        AgentsRunPhase, AgentsRunProblem, ClientError, CreateAgentRequest,
        INSTRUCTIONS_PREVIEW_CHARS, Lang, ThemeName, UpdateAgentRequest, agents_text,
        create_request_from_draft, dsh_theme_for, failure_copy, parse_tools, preview_text,
        problem_text, run_problem_text, turn_status_text, update_request_from_draft,
        validate_agent_draft, validate_run_message,
    };

    struct FakeSource {
        lists: Mutex<VecDeque<Result<AgentPage, ClientError>>>,
    }

    impl FakeSource {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                lists: Mutex::new(VecDeque::new()),
            })
        }

        fn controller() -> (AgentsController, Arc<Self>) {
            let source = Self::new();
            let controller = AgentsController::new(source.clone());
            (controller, source)
        }

        fn push_list(&self, result: Result<AgentPage, ClientError>) {
            self.lists.lock().unwrap().push_back(result);
        }

        fn pop_list(&self) -> Result<AgentPage, ClientError> {
            self.lists
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(AgentPage::default()))
        }
    }

    impl AgentDataSource for FakeSource {
        fn list_agents(
            &self,
            query: AgentQuery,
        ) -> AgentsFuture<'_, Result<AgentPage, ClientError>> {
            let _ = query;
            let result = self.pop_list();
            Box::pin(async move { result })
        }

        fn create_agent(
            &self,
            request: CreateAgentRequest,
        ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
            let _ = request;
            Box::pin(async { Err(ClientError::Unsupported("not scripted".to_owned())) })
        }

        fn update_agent(
            &self,
            id: String,
            request: UpdateAgentRequest,
        ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
            let _ = (id, request);
            Box::pin(async { Err(ClientError::Unsupported("not scripted".to_owned())) })
        }

        fn set_agent_enabled(
            &self,
            id: String,
            enabled: bool,
        ) -> AgentsFuture<'_, Result<AgentProfile, ClientError>> {
            let _ = (id, enabled);
            Box::pin(async { Err(ClientError::Unsupported("not scripted".to_owned())) })
        }

        fn delete_agent(&self, id: String) -> AgentsFuture<'_, Result<(), ClientError>> {
            let _ = id;
            Box::pin(async { Err(ClientError::Unsupported("not scripted".to_owned())) })
        }

        fn run_agent(
            &self,
            id: String,
            message: String,
        ) -> AgentsFuture<'_, Result<AgentRunResult, ClientError>> {
            let _ = (id, message);
            Box::pin(async { Err(ClientError::Unsupported("not scripted".to_owned())) })
        }
    }

    fn agent(id: &str, name: &str, enabled: bool) -> AgentProfile {
        AgentProfile {
            id: id.to_owned(),
            name: name.to_owned(),
            description: "reviews pull requests".to_owned(),
            instructions: "Review carefully".to_owned(),
            model: Some("gpt-test".to_owned()),
            tools: vec!["read_file".to_owned()],
            visibility: "private".to_owned(),
            enabled,
            created_at: 10,
            updated_at: 20,
        }
    }

    fn page(items: Vec<AgentProfile>, total: u64, offset: u32) -> AgentPage {
        AgentPage {
            items,
            total,
            limit: AGENTS_PAGE_LIMIT,
            offset,
        }
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: None,
            message: None,
        }
    }

    fn run_result(agent_id: &str, session_id: &str, status: &str, reply: &str) -> AgentRunResult {
        AgentRunResult {
            session_id: session_id.to_owned(),
            agent_id: agent_id.to_owned(),
            agent_name: "One".to_owned(),
            turn: TurnResult {
                turn_id: "turn_1".to_owned(),
                status: status.to_owned(),
                messages: if reply.is_empty() {
                    Vec::new()
                } else {
                    vec![MessageSummary {
                        id: "msg_2".to_owned(),
                        session_id: session_id.to_owned(),
                        seq: 2,
                        role: "assistant".to_owned(),
                        content: reply.to_owned(),
                        created_at: 30,
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        is_error: None,
                        attachments: Vec::new(),
                    }]
                },
                input_tokens: 11,
                output_tokens: 7,
                error: None,
            },
        }
    }

    fn failure(error: &ClientError) -> AgentFailure {
        AgentFailure::from_client_error(error)
    }

    #[test]
    fn draft_validation_normalizes_and_rejects_invalid_input() {
        let draft = validate_agent_draft(
            "  Code Reviewer  ",
            "  reviews pull requests  ",
            "  Review carefully  ",
            "  gpt-test  ",
            "read_file, grep， read_file\n",
        )
        .expect("valid draft");
        assert_eq!(draft.name, "Code Reviewer");
        assert_eq!(draft.description, "reviews pull requests");
        assert_eq!(
            draft.instructions, "  Review carefully  ",
            "instructions kept verbatim"
        );
        assert_eq!(draft.model.as_deref(), Some("gpt-test"));
        assert_eq!(draft.tools, vec!["read_file".to_owned(), "grep".to_owned()]);
        assert_eq!(
            parse_tools(" a, b，a "),
            vec!["a".to_owned(), "b".to_owned()]
        );
        let mut cleared = draft.clone();
        cleared.model = None;
        let update = update_request_from_draft(&cleared);
        assert!(matches!(update.model, Some(None)), "empty model clears it");
        assert!(
            update.enabled.is_none(),
            "content updates never change enabled"
        );
        let create = create_request_from_draft(&draft);
        assert_eq!(create.name, "Code Reviewer");
        assert_eq!(create.description.as_deref(), Some("reviews pull requests"));
        assert_eq!(create.instructions, "  Review carefully  ");
        assert_eq!(create.model.as_deref(), Some("gpt-test"));
        assert_eq!(create.tools, draft.tools);
        assert!(create.enabled);
        let empty_model =
            validate_agent_draft("n", "", "i", "   ", "").expect("blank model is optional");
        assert_eq!(empty_model.model, None);
        assert_eq!(
            create_request_from_draft(&empty_model).model,
            None,
            "blank model is omitted on create"
        );

        assert_eq!(
            validate_agent_draft(" ", "", "i", "", ""),
            Err(AgentDraftProblem::NameRequired)
        );
        assert_eq!(
            validate_agent_draft(&"n".repeat(AGENT_NAME_MAX_CHARS + 1), "", "i", "", ""),
            Err(AgentDraftProblem::NameTooLong)
        );
        assert_eq!(
            validate_agent_draft(
                "n",
                &"d".repeat(AGENT_DESCRIPTION_MAX_CHARS + 1),
                "i",
                "",
                ""
            ),
            Err(AgentDraftProblem::DescriptionTooLong)
        );
        assert_eq!(
            validate_agent_draft("n", "", "   ", "", ""),
            Err(AgentDraftProblem::InstructionsRequired)
        );
        assert_eq!(
            validate_agent_draft(
                "n",
                "",
                &"i".repeat(AGENT_INSTRUCTIONS_MAX_BYTES + 1),
                "",
                ""
            ),
            Err(AgentDraftProblem::InstructionsTooLong)
        );
        assert_eq!(
            validate_agent_draft("n", "", "i", &"m".repeat(AGENT_MODEL_MAX_CHARS + 1), ""),
            Err(AgentDraftProblem::ModelTooLong)
        );
        let too_many_tools = (0..AGENT_TOOLS_MAX_COUNT + 1)
            .map(|index| format!("t{index}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            validate_agent_draft("n", "", "i", "", &too_many_tools),
            Err(AgentDraftProblem::TooManyTools)
        );
        assert_eq!(
            validate_agent_draft("n", "", "i", "", &"t".repeat(AGENT_TOOL_NAME_MAX_CHARS + 1)),
            Err(AgentDraftProblem::ToolTooLong)
        );
        assert_eq!(
            validate_agent_draft("n\0", "", "i", "", ""),
            Err(AgentDraftProblem::Nul)
        );
        assert_eq!(
            validate_agent_draft("n", "", "i", "m\0", ""),
            Err(AgentDraftProblem::Nul)
        );

        // Exactly-at-limit values are accepted.
        let max = validate_agent_draft(
            &"n".repeat(AGENT_NAME_MAX_CHARS),
            &"d".repeat(AGENT_DESCRIPTION_MAX_CHARS),
            &"i".repeat(AGENT_INSTRUCTIONS_MAX_BYTES),
            &"m".repeat(AGENT_MODEL_MAX_CHARS),
            &(0..AGENT_TOOLS_MAX_COUNT)
                .map(|index| format!("t{index}"))
                .collect::<Vec<_>>()
                .join(","),
        )
        .expect("limits are inclusive");
        assert_eq!(max.name.chars().count(), AGENT_NAME_MAX_CHARS);
        assert_eq!(max.tools.len(), AGENT_TOOLS_MAX_COUNT);
        assert_eq!(
            preview_text(
                &"x".repeat(INSTRUCTIONS_PREVIEW_CHARS + 4),
                INSTRUCTIONS_PREVIEW_CHARS
            )
            .chars()
            .count(),
            INSTRUCTIONS_PREVIEW_CHARS + 1
        );
    }

    #[test]
    fn failure_classification_maps_real_client_errors() {
        assert_eq!(failure(&http_error(400)), AgentFailure::InvalidInput);
        assert_eq!(failure(&http_error(413)), AgentFailure::InvalidInput);
        assert_eq!(failure(&http_error(409)), AgentFailure::Conflict);
        assert_eq!(
            failure(&ClientError::HttpStatus {
                status: 409,
                code: Some("agent_disabled".to_owned()),
                message: None,
            }),
            AgentFailure::Disabled,
            "409 agent_disabled is a distinct disabled rejection, not a name conflict"
        );
        assert_eq!(
            failure(&ClientError::HttpStatus {
                status: 409,
                code: Some("turn_conflict".to_owned()),
                message: None,
            }),
            AgentFailure::Conflict
        );
        assert_eq!(failure(&http_error(401)), AgentFailure::Unauthenticated);
        assert_eq!(failure(&http_error(403)), AgentFailure::Forbidden);
        assert_eq!(failure(&http_error(404)), AgentFailure::NotFound);
        assert_eq!(failure(&http_error(500)), AgentFailure::Storage);
        assert_eq!(failure(&http_error(503)), AgentFailure::Storage);
        assert_eq!(failure(&http_error(418)), AgentFailure::Other);
        assert_eq!(
            failure(&ClientError::Unauthenticated("x".to_owned())),
            AgentFailure::Unauthenticated
        );
        assert_eq!(
            failure(&ClientError::Unsupported("x".to_owned())),
            AgentFailure::Unsupported
        );
        assert_eq!(
            failure(&ClientError::Transport {
                kind: TransportErrorKind::Connect,
                message: "x".to_owned(),
            }),
            AgentFailure::Other
        );
        assert_eq!(
            failure(&ClientError::InvalidResponse("x".to_owned())),
            AgentFailure::Other
        );
        assert!(AgentFailure::Storage.is_transient());
        assert!(!AgentFailure::Conflict.is_transient());
        let zh = agents_text(Lang::ZhCn);
        let en = agents_text(Lang::EnUs);
        let ar = agents_text(Lang::Ar);
        assert_eq!(failure_copy(zh, AgentFailure::Conflict).0, "名称冲突");
        assert_eq!(
            failure_copy(en, AgentFailure::Unauthenticated).0,
            "Sign in required"
        );
        assert_eq!(
            failure_copy(ar, AgentFailure::NotFound).0,
            "الوكيل غير موجود"
        );
        assert_eq!(
            problem_text(zh, AgentDraftProblem::NameRequired),
            "请输入名称。"
        );
        assert_eq!(
            problem_text(en, AgentDraftProblem::InstructionsTooLong),
            "Instructions can be at most 16 KiB (UTF-8)."
        );
        assert_eq!(
            problem_text(ar, AgentDraftProblem::ModelTooLong),
            "مرجع النموذج حتى 200 حرف."
        );
        assert_eq!(failure_copy(zh, AgentFailure::Disabled).0, "Agent 已停用");
        assert_eq!(
            run_problem_text(zh, AgentsRunProblem::TooLong),
            "消息最多 48 KiB（UTF-8）。"
        );
        assert_eq!(
            run_problem_text(en, AgentsRunProblem::Empty),
            "Enter a message to run."
        );
        assert_eq!(
            run_problem_text(ar, AgentsRunProblem::Nul),
            "لا يجوز أن تحتوي الرسالة على حرف NUL."
        );
        assert_eq!(turn_status_text(zh, "completed"), "已完成");
        assert_eq!(turn_status_text(en, "failed"), "Failed");
        assert_eq!(turn_status_text(ar, "cancelled"), "ملغى");
        assert_eq!(turn_status_text(en, "other"), "Unknown status");
    }

    #[test]
    fn all_agents_text_has_three_non_empty_languages() {
        for lang in Lang::ALL {
            let text = agents_text(*lang);
            let fields = [
                text.title,
                text.subtitle,
                text.new_agent,
                text.refresh,
                text.search_placeholder,
                text.search_label,
                text.clear_search,
                text.all,
                text.enabled_filter,
                text.disabled_filter,
                text.enable,
                text.disable,
                text.enabled_pill,
                text.disabled_pill,
                text.edit,
                text.delete,
                text.delete_confirm,
                text.deleting,
                text.working,
                text.count_label,
                text.empty_title,
                text.empty_body,
                text.no_results_title,
                text.no_results_body,
                text.clear_filters,
                text.loading,
                text.loading_more,
                text.load_more,
                text.loaded_all,
                text.retry,
                text.editor_new,
                text.editor_edit,
                text.name_label,
                text.description_label,
                text.instructions_label,
                text.model_label,
                text.tools_label,
                text.name_placeholder,
                text.description_placeholder,
                text.instructions_placeholder,
                text.model_placeholder,
                text.tools_placeholder,
                text.save,
                text.saving,
                text.cancel,
                text.limits_hint,
                text.fields_hint,
                text.unsupported_note,
                text.run,
                text.run_title,
                text.run_message_label,
                text.run_message_placeholder,
                text.run_message_hint,
                text.run_submit,
                text.run_running,
                text.run_running_body,
                text.run_close,
                text.run_result_title,
                text.run_result_session,
                text.run_result_agent,
                text.run_result_tokens,
                text.run_result_status,
                text.run_result_no_output,
                text.run_turn_status_completed,
                text.run_turn_status_failed,
                text.run_turn_status_cancelled,
                text.run_turn_status_other,
                text.run_turn_error,
                text.run_current_provider_note,
                text.run_view_session_note,
                text.disabled_run_hint,
                text.run_problem_empty,
                text.run_problem_too_long,
                text.run_problem_nul,
                text.no_description,
                text.no_model,
                text.no_tools,
                text.updated_label,
                text.visibility_label,
                text.visibility_private,
                text.auth_title,
                text.auth_body,
                text.forbidden_title,
                text.forbidden_body,
                text.invalid_title,
                text.invalid_body,
                text.not_found_title,
                text.not_found_body,
                text.disabled_title,
                text.disabled_body,
                text.conflict_title,
                text.conflict_body,
                text.unsupported_title,
                text.unsupported_body,
                text.storage_title,
                text.storage_body,
                text.other_title,
                text.other_body,
                text.problem_name_required,
                text.problem_name_too_long,
                text.problem_description_too_long,
                text.problem_instructions_required,
                text.problem_instructions_too_long,
                text.problem_model_too_long,
                text.problem_too_many_tools,
                text.problem_tool_too_long,
                text.problem_nul,
            ];
            for (index, field) in fields.iter().enumerate() {
                assert!(
                    !field.trim().is_empty(),
                    "{lang:?} text field {index} is empty"
                );
            }
        }
    }

    #[test]
    fn list_loads_searches_filters_paginates_and_keeps_real_errors() {
        let (mut controller, source) = FakeSource::controller();
        assert_eq!(controller.phase(), AgentsLoad::Idle);
        assert_eq!(controller.total(), 0);
        assert!(!controller.has_more());

        // A failed first page is a real failure, never a fake empty list.
        source.push_list(Err(http_error(500)));
        let generation = controller.begin_refresh();
        let result = source.pop_list().map_err(|error| failure(&error));
        let applied = controller.apply_list(generation, 0, result);
        assert!(applied.accepted);
        assert!(!applied.succeeded);
        assert_eq!(applied.event, None);
        assert_eq!(
            controller.phase(),
            AgentsLoad::Failed(AgentFailure::Storage)
        );
        assert!(controller.items().is_empty());

        // A 401 failure maps to Unauthenticated and emits the event for the Shell.
        source.push_list(Err(http_error(401)));
        let generation = controller.begin_refresh();
        let result = source.pop_list().map_err(|error| failure(&error));
        let applied = controller.apply_list(generation, 0, result);
        assert_eq!(applied.event, Some(AgentsEvent::Unauthenticated));
        assert_eq!(
            controller.phase(),
            AgentsLoad::Failed(AgentFailure::Unauthenticated)
        );

        // A stale response from an older generation is ignored.
        let old_generation = controller.begin_refresh();
        let new_generation = controller.begin_refresh();
        let applied = controller.apply_list(
            old_generation,
            0,
            Ok(page(vec![agent("agent_old", "Old", false)], 1, 0)),
        );
        assert_eq!(applied, AgentsApplied::default());
        assert_eq!(controller.phase(), AgentsLoad::Loading);
        assert!(controller.items().is_empty());

        // First page of two items, total three.
        let applied = controller.apply_list(
            new_generation,
            0,
            Ok(page(
                vec![
                    agent("agent_1", "One", true),
                    agent("agent_2", "Two", false),
                ],
                3,
                0,
            )),
        );
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(controller.phase(), AgentsLoad::Ready);
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.total(), 3);
        assert!(controller.has_more());

        // Load more asks for offset = loaded count, dedupes by id and updates the total.
        let (generation, offset) = controller.begin_load_more().expect("more available");
        assert_eq!(offset, 2);
        assert!(controller.loading_more());
        assert!(
            controller.begin_load_more().is_none(),
            "one load-more at a time"
        );
        let applied = controller.apply_list(
            generation,
            offset,
            Ok(page(
                vec![
                    agent("agent_2", "Two", false),
                    agent("agent_3", "Three", false),
                ],
                3,
                offset,
            )),
        );
        assert!(applied.succeeded);
        assert!(!controller.loading_more());
        assert_eq!(controller.items().len(), 3);
        assert_eq!(
            controller
                .items()
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["agent_1", "agent_2", "agent_3"]
        );
        assert!(!controller.has_more());
        assert!(controller.begin_load_more().is_none());

        // A load-more failure keeps the loaded items and exposes the real error.
        controller.total = 5;
        let (generation, offset) = controller.begin_load_more().expect("more again");
        let applied = controller.apply_list(generation, offset, Err(AgentFailure::Storage));
        assert!(!applied.succeeded);
        assert_eq!(controller.items().len(), 3);
        assert_eq!(controller.load_more_error(), Some(AgentFailure::Storage));

        // Search and enabled filter are passed to the real query, trimmed and bounded.
        controller.set_search("  reviewer rust  ");
        assert_eq!(controller.search(), "reviewer rust");
        controller.set_filter(Some(true));
        let query = controller.query(3);
        assert_eq!(query.search.as_deref(), Some("reviewer rust"));
        assert_eq!(query.enabled, Some(true));
        assert_eq!(query.limit, AGENTS_PAGE_LIMIT);
        assert_eq!(query.offset, 3);
        assert!(controller.has_active_filters());
        controller.clear_filters();
        assert!(!controller.has_active_filters());
        assert_eq!(controller.query(0).search, None);
        assert_eq!(controller.query(0).enabled, None);
        let long = "x".repeat(AGENT_SEARCH_MAX_CHARS + 50);
        controller.set_search(&long);
        assert_eq!(controller.search().chars().count(), AGENT_SEARCH_MAX_CHARS);
    }

    #[test]
    fn save_create_edit_and_errors_keep_draft_state() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(vec![agent("agent_1", "One", true)], 1, 0)),
        );

        // Create: form opens, save begins, success closes the form and prepends the real record.
        assert!(controller.open_create());
        assert!(controller.form_open());
        assert_eq!(controller.editing_id(), None);
        let epoch = controller.begin_save().expect("save starts");
        assert!(controller.saving());
        assert!(controller.begin_save().is_none(), "only one save at a time");
        assert!(!controller.open_create(), "cannot reopen while saving");
        let draft = validate_agent_draft("Two", "desc", "instructions", "gpt-test", "read_file")
            .expect("valid draft");
        let request = create_request_from_draft(&draft);
        let created = AgentProfile {
            id: "agent_2".to_owned(),
            name: "Two".to_owned(),
            model: Some("gpt-test".to_owned()),
            tools: vec!["read_file".to_owned()],
            ..agent("agent_2", "Two", true)
        };
        let applied = controller.apply_save(epoch, Ok(created.clone()));
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(applied.event, None);
        assert!(!controller.form_open());
        assert!(!controller.saving());
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.items()[0].id, "agent_2");
        assert_eq!(controller.total(), 2);
        assert_eq!(request.name, "Two");
        assert_eq!(request.instructions, "instructions");

        // A failed save keeps the form open and records the real failure.
        assert!(controller.open_create());
        let epoch = controller.begin_save().expect("save starts");
        let applied = controller.apply_save(epoch, Err(AgentFailure::Conflict));
        assert!(applied.accepted && !applied.succeeded);
        assert_eq!(controller.mutation_error(), Some(AgentFailure::Conflict));
        assert!(controller.form_open(), "failed save keeps the draft form");
        assert!(!controller.saving());

        // 401 on save reports Unauthenticated while keeping the draft.
        let epoch = controller.begin_save().expect("retry save");
        let applied = controller.apply_save(epoch, Err(AgentFailure::Unauthenticated));
        assert_eq!(applied.event, Some(AgentsEvent::Unauthenticated));
        assert_eq!(
            controller.mutation_error(),
            Some(AgentFailure::Unauthenticated)
        );
        assert!(controller.form_open());

        // Close and edit an existing item: success replaces it by id without duplicating.
        controller.close_form();
        assert!(!controller.form_open());
        assert!(controller.open_edit(&controller.items()[1].clone()));
        assert_eq!(controller.editing_id(), Some("agent_1"));
        let epoch = controller.begin_save().expect("edit save");
        let applied = controller.apply_save(epoch, Ok(agent("agent_1", "Renamed", true)));
        assert!(applied.succeeded);
        assert_eq!(controller.items().len(), 2);
        assert_eq!(
            controller
                .items()
                .iter()
                .find(|item| item.id == "agent_1")
                .expect("still there")
                .name,
            "Renamed"
        );
        assert_eq!(controller.total(), 2, "edit must not bump total");

        // Stale save epochs are ignored.
        assert!(controller.open_create());
        let old_epoch = controller.begin_save().expect("save starts");
        controller.close_form();
        // close_form is ignored while saving, so finish it first.
        let _ = controller.apply_save(old_epoch, Err(AgentFailure::Other));
        let stale_epoch = controller.begin_save().expect("second save");
        let applied = controller.apply_save(stale_epoch + 7, Ok(agent("agent_9", "Stale", true)));
        assert_eq!(applied, AgentsApplied::default());
        assert!(controller.saving(), "stale result must not clear saving");
        let _ = controller.apply_save(stale_epoch, Err(AgentFailure::Other));
    }

    #[test]
    fn toggle_delete_confirm_and_failures_preserve_real_state() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(
                vec![
                    agent("agent_1", "One", true),
                    agent("agent_2", "Two", false),
                ],
                2,
                0,
            )),
        );

        // Toggle: begin → success replaces the item; failure preserves its prior state.
        let epoch = controller.begin_toggle("agent_1").expect("toggle starts");
        assert_eq!(controller.toggling_id(), Some("agent_1"));
        assert!(controller.begin_toggle("agent_2").is_none());
        let disabled = agent("agent_1", "One", false);
        let applied = controller.apply_toggle(epoch, "agent_1", Ok(disabled));
        assert!(applied.succeeded);
        assert_eq!(controller.toggling_id(), None);
        assert!(!controller.items()[0].enabled);

        let epoch = controller.begin_toggle("agent_2").expect("toggle starts");
        let applied = controller.apply_toggle(epoch, "agent_2", Err(AgentFailure::Storage));
        assert!(!applied.succeeded);
        assert_eq!(controller.mutation_error(), Some(AgentFailure::Storage));
        assert!(
            !controller.items()[1].enabled,
            "failed toggle must preserve the real state"
        );

        // A returned record with a different id is rejected, not applied.
        let epoch = controller.begin_toggle("agent_2").expect("toggle starts");
        let applied = controller.apply_toggle(epoch, "agent_2", Ok(agent("agent_1", "One", true)));
        assert!(!applied.succeeded);
        assert_eq!(controller.mutation_error(), Some(AgentFailure::Other));

        // Toggle 401 emits the event.
        let epoch = controller.begin_toggle("agent_2").expect("toggle starts");
        let applied = controller.apply_toggle(epoch, "agent_2", Err(AgentFailure::Unauthenticated));
        assert_eq!(applied.event, Some(AgentsEvent::Unauthenticated));

        // Delete: the first click only arms confirmation; the second confirms.
        assert!(!controller.request_delete("agent_1"));
        assert_eq!(controller.pending_delete(), Some("agent_1"));
        assert!(!controller.request_delete("agent_2"));
        assert_eq!(controller.pending_delete(), Some("agent_2"));
        assert!(controller.request_delete("agent_2"));
        let epoch = controller.begin_delete("agent_2").expect("delete starts");
        assert_eq!(controller.deleting_id(), Some("agent_2"));
        assert_eq!(controller.pending_delete(), None);

        // Failed delete keeps the item and records the real error.
        let applied = controller.apply_delete(epoch, "agent_2", Err(AgentFailure::Storage));
        assert!(!applied.succeeded);
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.total(), 2);
        assert_eq!(controller.mutation_error(), Some(AgentFailure::Storage));
        assert_eq!(controller.deleting_id(), None);

        // Successful delete removes the item and decrements the total.
        let epoch = controller.begin_delete("agent_2").expect("delete starts");
        let applied = controller.apply_delete(epoch, "agent_2", Ok(()));
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.total(), 1);
        assert_eq!(controller.items()[0].id, "agent_1");

        // Stale epochs are ignored.
        let epoch = controller.begin_delete("agent_1").expect("delete starts");
        let applied = controller.apply_delete(epoch + 1, "agent_1", Ok(()));
        assert_eq!(applied, AgentsApplied::default());
        assert_eq!(controller.items().len(), 1, "stale delete must not apply");
        let applied = controller.apply_delete(epoch, "agent_1", Err(AgentFailure::Conflict));
        assert_eq!(applied.event, None);
        assert_eq!(controller.items().len(), 1);
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = FakeSource::new();
        let theme = dsh_theme_for(ThemeName::ChironDark);
        let mut page = AgentsPage::from_source(source, theme, Lang::ZhCn);
        assert_eq!(page.theme().name, ThemeName::ChironDark);
        assert_eq!(page.lang(), Lang::ZhCn);
        assert_eq!(page.controller().phase(), AgentsLoad::Idle);

        assert!(page.set_lang(Lang::EnUs));
        assert!(!page.set_lang(Lang::EnUs));
        assert_eq!(page.lang(), Lang::EnUs);
        assert!(page.set_theme_name(ThemeName::ChironLight));
        assert_eq!(page.theme().name, ThemeName::ChironLight);
        assert!(!page.set_theme_name(ThemeName::ChironLight));
        let _ = page.set_theme(theme);
        assert_eq!(page.theme().name, ThemeName::ChironDark);
        assert!(page.controller().items().is_empty());
    }

    #[test]
    fn run_message_validation_matches_gateway_and_client_limits() {
        assert_eq!(validate_run_message(""), Err(AgentsRunProblem::Empty));
        assert_eq!(validate_run_message(" \n\t "), Err(AgentsRunProblem::Empty));
        assert_eq!(
            validate_run_message("hi\0there"),
            Err(AgentsRunProblem::Nul)
        );
        let oversized = "x".repeat(AGENT_RUN_MESSAGE_MAX_BYTES + 1);
        assert_eq!(
            validate_run_message(&oversized),
            Err(AgentsRunProblem::TooLong)
        );
        let exact = "x".repeat(AGENT_RUN_MESSAGE_MAX_BYTES);
        assert_eq!(validate_run_message(&exact), Ok(exact.clone()));
        // The limit is in UTF-8 bytes, matching the gateway's String::len check.
        let multibyte = "é".repeat(AGENT_RUN_MESSAGE_MAX_BYTES / 2 + 1);
        assert_eq!(
            validate_run_message(&multibyte),
            Err(AgentsRunProblem::TooLong)
        );
        // The message is passed through verbatim (not trimmed).
        assert_eq!(
            validate_run_message("  hello  "),
            Ok("  hello  ".to_owned())
        );
        assert_eq!(AGENT_RUN_MESSAGE_MAX_BYTES, 48 * 1024);
    }

    #[test]
    fn run_one_shot_blocks_duplicates_and_keeps_real_result() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(
                vec![
                    agent("agent_1", "One", true),
                    agent("agent_2", "Two", false),
                ],
                2,
                0,
            )),
        );
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);
        assert_eq!(controller.run_target(), None);
        assert!(!controller.is_running());
        assert!(!controller.is_busy());

        // Disabled agents cannot open the run panel.
        assert!(!controller.open_run(&agent("agent_2", "Two", false)));
        assert_eq!(controller.run_target(), None);
        assert!(controller.begin_run().is_none(), "no target, no run");

        // Enabled agent: the target is fixed with id + name; no request yet.
        let first = controller.items()[0].clone();
        assert!(controller.open_run(&first));
        let target = controller.run_target().expect("run target");
        assert_eq!(target.id, "agent_1");
        assert_eq!(target.name, "One");
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);

        // begin_run returns the target id; duplicates and concurrent mutations are rejected.
        let (epoch, id) = controller.begin_run().expect("run starts");
        assert_eq!(id, "agent_1");
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Running);
        assert!(controller.is_running());
        assert!(controller.is_busy());
        assert!(controller.begin_run().is_none(), "single-flight run");
        let second = controller.items()[1].clone();
        assert!(
            !controller.open_run(&second),
            "cannot switch targets while running"
        );
        assert!(!controller.open_run(&first));
        assert!(!controller.open_create());
        assert!(!controller.open_edit(&first));
        assert!(!controller.request_delete("agent_1"));
        assert!(controller.begin_save().is_none());
        assert!(controller.begin_toggle("agent_1").is_none());
        assert!(controller.begin_delete("agent_1").is_none());
        controller.close_run();
        assert_eq!(
            controller.run_target().map(|target| target.id.as_str()),
            Some("agent_1"),
            "cannot close while running"
        );

        // Stale epochs and mismatched agent ids are never applied as this run's result.
        let applied = controller.apply_run(
            epoch + 9,
            "agent_1",
            Ok(run_result("agent_1", "sess_stale", "completed", "stale")),
        );
        assert_eq!(applied, AgentsApplied::default());
        assert!(
            controller.is_running(),
            "stale result must not clear running"
        );
        let applied = controller.apply_run(
            epoch,
            "agent_1",
            Ok(run_result(
                "agent_other",
                "sess_other",
                "completed",
                "wrong agent",
            )),
        );
        assert!(!applied.succeeded);
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Failed(AgentFailure::Other)
        );
        assert!(!controller.is_running());

        // Retry after a failure is allowed; success keeps the real run result for display.
        let (epoch, id) = controller.begin_run().expect("retry starts");
        let result = run_result(&id, "sess_real", "completed", "real profile reply");
        let applied = controller.apply_run(epoch, &id, Ok(result.clone()));
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(applied.event, Some(AgentsEvent::SessionCreated));
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Completed(result.clone())
        );
        assert_eq!(result.session_id, "sess_real");
        assert_eq!(result.turn.status, "completed");
        assert_eq!(result.turn.messages[0].content, "real profile reply");
        assert!(!controller.is_running());
        assert!(
            !controller.is_busy(),
            "a finished run no longer blocks CRUD"
        );
        assert_eq!(
            controller.run_target().map(|target| target.id.as_str()),
            Some("agent_1")
        );

        // Opening the editor closes the run panel; reopening the same agent starts Idle.
        assert!(controller.open_edit(&first));
        assert_eq!(controller.run_target(), None);
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);
        controller.close_form();
        assert!(controller.open_run(&first));
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);
        controller.close_run();
        assert_eq!(controller.run_target(), None);

        // Switching to another enabled agent resets the phase to Idle.
        let mut both_enabled = controller.items().to_vec();
        both_enabled[1].enabled = true;
        assert!(controller.open_run(&both_enabled[1]));
        assert_eq!(
            controller.run_target().map(|target| target.id.as_str()),
            Some("agent_2")
        );
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);
    }

    #[test]
    fn run_success_requests_session_refresh_only_with_a_real_session_id() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(vec![agent("agent_1", "One", true)], 1, 0)),
        );
        let target = controller.items()[0].clone();
        assert!(controller.open_run(&target));

        // A turn-level failure still returned a real persisted session id.
        let (epoch, id) = controller.begin_run().expect("run starts");
        let failed_turn = run_result(&id, "sess_failed_turn", "failed", "");
        let applied = controller.apply_run(epoch, &id, Ok(failed_turn.clone()));
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(applied.event, Some(AgentsEvent::SessionCreated));
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Completed(failed_turn)
        );

        // An accepted response without a real session id must not ask Shell to refresh.
        let (epoch, id) = controller.begin_run().expect("second run starts");
        let applied =
            controller.apply_run(epoch, &id, Ok(run_result(&id, "   ", "completed", "reply")));
        assert!(applied.accepted && applied.succeeded);
        assert_eq!(applied.event, None);
    }

    #[test]
    fn run_rejections_preserve_target_and_emit_unauthenticated() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(vec![agent("agent_1", "One", true)], 1, 0)),
        );
        let item = controller.items()[0].clone();
        assert!(controller.open_run(&item));

        // 409 agent_disabled from the real backend maps to Disabled and keeps the panel open.
        let disabled = failure(&ClientError::HttpStatus {
            status: 409,
            code: Some("agent_disabled".to_owned()),
            message: Some("internal detail that must not reach the UI".to_owned()),
        });
        let (epoch, id) = controller.begin_run().expect("run starts");
        let applied = controller.apply_run(epoch, &id, Err(disabled));
        assert!(applied.accepted && !applied.succeeded);
        assert_eq!(applied.event, None);
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Failed(AgentFailure::Disabled)
        );
        assert_eq!(
            controller.run_target().map(|target| target.id.as_str()),
            Some("agent_1")
        );
        assert!(!controller.is_busy());

        // Not found / forbidden / storage stay distinct; retries reuse the same target.
        for (status, expected) in [
            (404, AgentFailure::NotFound),
            (403, AgentFailure::Forbidden),
            (503, AgentFailure::Storage),
        ] {
            let (epoch, id) = controller.begin_run().expect("retry starts");
            let applied = controller.apply_run(epoch, &id, Err(failure(&http_error(status))));
            assert!(!applied.succeeded);
            assert_eq!(applied.event, None);
            assert_eq!(controller.run_phase(), &AgentsRunPhase::Failed(expected));
        }

        // 401 emits the Shell event and keeps the classified failure in the run panel.
        let (epoch, id) = controller.begin_run().expect("retry starts");
        let applied = controller.apply_run(epoch, &id, Err(AgentFailure::Unauthenticated));
        assert!(!applied.succeeded);
        assert_eq!(applied.event, Some(AgentsEvent::Unauthenticated));
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Failed(AgentFailure::Unauthenticated)
        );
        assert!(controller.run_target().is_some());

        // Transport failures are "Other"; raw client text (possibly with secrets) is not stored.
        let (epoch, id) = controller.begin_run().expect("retry starts");
        let applied = controller.apply_run(
            epoch,
            &id,
            Err(failure(&ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                message: "token=sk-secret".to_owned(),
            })),
        );
        assert_eq!(
            controller.run_phase(),
            &AgentsRunPhase::Failed(AgentFailure::Other)
        );
        assert_eq!(applied.event, None);

        // Local run problems are tracked separately and cleared when a run begins.
        controller.set_run_problem(Some(AgentsRunProblem::Empty));
        assert_eq!(controller.run_problem(), Some(AgentsRunProblem::Empty));
        let (epoch, id) = controller.begin_run().expect("retry starts");
        assert_eq!(controller.run_problem(), None);
        let _ = controller.apply_run(epoch, &id, Err(AgentFailure::Storage));
        controller.close_run();
        assert_eq!(controller.run_target(), None);
        assert_eq!(controller.run_phase(), &AgentsRunPhase::Idle);
    }
}
