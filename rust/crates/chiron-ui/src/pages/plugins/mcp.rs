//! Plugins 页面内的「MCP 服务器」真实管理区。
//!
//! 数据只来自网关真实的 `/v1/plugins/mcp` 管理接口（见 `chiron_client` 的 MCP DTO）：
//! 列表 / 创建 / 读取 / 全量更新 / 删除一个 server 配置，以及 `status`、`health`、`tools`。
//! 这些接口只接受带 `admin:write` 的交互式会话，API Key 一律 403；因此本区**不**根据
//! 当前用户角色猜测权限：非管理员会看到网关真实返回的 403，并且看不到任何可编辑的
//! 服务器列表（伪造“可编辑”状态是不可能的）。
//!
//! - 列表：id、enabled、approvalPolicy、程序路径、环境变量引用名、最近观测到的真实
//!   phase/health 与 error；列表加载完成后会并行请求每个 server 的 `status`（不启动子
//!   进程的快照）来填充真实阶段。
//! - 创建 / 编辑：id、program（绝对路径）、args（每行一个）、envRefs（只填环境变量名，
//!   不填值）、enabled、enabledTools / disabledTools、审批策略与超时/上限。服务端强制
//!   `require_for_all`（历史值会被归一化），页面把该唯一有效值显示为不可改的选择项并
//!   明确说明每次调用都要审批。
//! - 删除：二次确认（先点删除进入待确认，再点确认删除才发真实 DELETE）。
//! - 健康检查 / 发现工具：真实触发 `GET .../health` 与 `GET .../tools`，展示真实 phase、
//!   error、工具清单、描述、输入 schema、只读/破坏性提示与审批要求；不可用时显示真实
//!   的 `unavailable` 状态与脱敏原因，不伪造工具。
//! - 保存 / 删除成功后重新拉取列表；401 清空本区并通知宿主切换登录。
//! - 401/403/404/409/503/400 等本地化为页面内文案（类别来自 `ClientError`，不展示自由
//!   文本）；没有客户端时显示真实的 Unsupported 状态。
//!
//! 现有插件工具启停列表仍由父模块渲染；`use_mcp` 与 `mcp:<server>/<tool>` 偏好键在
//! `PUT /v1/plugins/tools/{name}` 中作为单个路径段编码，不需要本区额外处理。MCP 调用的
//! 审批弹窗由 Chat 页基于网关事件驱动，本页不提供任何审批或 OAuth/安装按钮。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, McpApprovalPolicy, McpServer, McpServerInput, McpServerList,
    McpServerPhase, McpServerStatus, McpServerTools, McpTool, is_valid_mcp_env_name,
    is_valid_mcp_server_id, is_valid_mcp_tool_name,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use super::{PluginsEvent, PluginsFuture, PluginsPage};
use crate::components::{
    Badge, BadgeTone, Button, ButtonSize, IconButton, InputField, TextareaField, apply_type, color,
};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_4, DSH_SPACE_6,
    DSH_SPACE_8, DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_20, DSH_SPACE_24,
    DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG,
    DSH_TYPE_TITLE_M,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};

// ---------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------

/// MCP 管理区的最小数据源：全部是真实的 `/v1/plugins/mcp` 管理接口。
///
/// 故意没有审批、OAuth、安装或“模拟在线”方法——这些能力不由本页提供。
pub trait McpSource: Send + Sync {
    /// `GET /v1/plugins/mcp`。
    fn list_servers(&self) -> PluginsFuture<'_, Result<McpServerList, ClientError>>;
    /// `POST /v1/plugins/mcp`。
    fn create_server<'a>(
        &'a self,
        input: &'a McpServerInput,
    ) -> PluginsFuture<'a, Result<McpServer, ClientError>>;
    /// `PUT /v1/plugins/mcp/{id}`（全量替换）。
    fn update_server<'a>(
        &'a self,
        id: &'a str,
        input: &'a McpServerInput,
    ) -> PluginsFuture<'a, Result<McpServer, ClientError>>;
    /// `DELETE /v1/plugins/mcp/{id}`。
    fn delete_server<'a>(&'a self, id: &'a str) -> PluginsFuture<'a, Result<(), ClientError>>;
    /// `GET /v1/plugins/mcp/{id}/status`（快照，不触发连接）。
    fn server_status<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>>;
    /// `GET /v1/plugins/mcp/{id}/health`（真实懒发现）。
    fn server_health<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>>;
    /// `GET /v1/plugins/mcp/{id}/tools`（真实 `list_capabilities`）。
    fn server_tools<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerTools, ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`McpSource`]。
pub struct ClientMcpSource {
    client: Arc<dyn ChironClient>,
}

impl ClientMcpSource {
    /// 包装真实客户端；不缓存任何环境变量或密钥。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl McpSource for ClientMcpSource {
    fn list_servers(&self) -> PluginsFuture<'_, Result<McpServerList, ClientError>> {
        Box::pin(async move { self.client.list_mcp_servers().await })
    }

    fn create_server<'a>(
        &'a self,
        input: &'a McpServerInput,
    ) -> PluginsFuture<'a, Result<McpServer, ClientError>> {
        Box::pin(async move { self.client.create_mcp_server(input).await })
    }

    fn update_server<'a>(
        &'a self,
        id: &'a str,
        input: &'a McpServerInput,
    ) -> PluginsFuture<'a, Result<McpServer, ClientError>> {
        Box::pin(async move { self.client.update_mcp_server(id, input).await })
    }

    fn delete_server<'a>(&'a self, id: &'a str) -> PluginsFuture<'a, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_mcp_server(id).await })
    }

    fn server_status<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>> {
        Box::pin(async move { self.client.get_mcp_server_status(id).await })
    }

    fn server_health<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>> {
        Box::pin(async move { self.client.check_mcp_server_health(id).await })
    }

    fn server_tools<'a>(
        &'a self,
        id: &'a str,
    ) -> PluginsFuture<'a, Result<McpServerTools, ClientError>> {
        Box::pin(async move { self.client.list_mcp_server_tools(id).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientMcpSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误类别（只保留稳定类别，不保存服务端自由文本）
// ---------------------------------------------------------------------------

/// MCP 管理区可本地化的错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpUiError {
    /// 401 / 本地无令牌：会话已失效。
    Unauthenticated,
    /// 400 / 422：配置被网关拒绝（含未知字段、非法路径、非法 env 名称等）。
    BadRequest,
    /// 403：当前会话没有 `admin:write`（API Key 一律 403）。
    Forbidden,
    /// 404：server 不存在或属于其他租户。
    NotFound,
    /// 409：id 重复或超出每租户数量上限。
    Conflict,
    /// 503：网关未注入 MCP 存储。
    ServiceUnavailable,
    /// 其它 5xx、传输失败或响应过大。
    Unavailable,
    /// 成功状态码但响应不符合契约。
    InvalidResponse,
    /// `Unsupported`：当前客户端/构建不支持。
    Unsupported,
    /// 未分类错误。
    Unknown,
}

impl McpUiError {
    /// 把 client 错误归类为可本地化的类别；丢弃原始消息。
    pub fn from_client(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::InvalidResponse(_) => Self::InvalidResponse,
            ClientError::Config(_) => Self::Unknown,
            ClientError::Transport { .. } | ClientError::ResponseTooLarge { .. } => {
                Self::Unavailable
            }
            ClientError::HttpStatus { status, .. } => match *status {
                401 => Self::Unauthenticated,
                400 | 422 => Self::BadRequest,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 => Self::Conflict,
                503 => Self::ServiceUnavailable,
                500..=599 => Self::Unavailable,
                _ => Self::Unknown,
            },
        }
    }

    /// 是否表示会话已不可用（需要通知宿主切到登录流程）。
    pub fn is_unauthenticated(self) -> bool {
        self == Self::Unauthenticated
    }
}

impl From<&ClientError> for McpUiError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 表单：纯值 / 校验问题 / 构建请求
// ---------------------------------------------------------------------------

/// 表单校验问题（与网关校验对齐的本地提示；网关仍会再次校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpFormProblem {
    /// id 为空或不符合 `[a-z0-9][a-z0-9_-]{0,31}`。
    ServerId,
    /// program 为空。
    ProgramEmpty,
    /// program 不是绝对路径。
    ProgramNotAbsolute,
    /// program 超过 4096 字符。
    ProgramTooLong,
    /// program 是脚本文件（bat/cmd/ps1/js/sh 等），网关禁止直接执行。
    ProgramScript,
    /// envRefs 里有不是环境变量名称的条目（例如填了值）。
    EnvNotName,
    /// enabledTools / disabledTools 里有非法工具名。
    ToolName,
    /// 超时/上限不是正整数。
    Number,
}

/// 表单的原始字符串值（无窗口测试可直接构造）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpFormValues {
    /// 服务器 id（创建时必填，编辑时以路径为准）。
    pub id: String,
    /// 可执行文件绝对路径。
    pub program: String,
    /// 参数，每行一个。
    pub args: String,
    /// 环境变量引用（名称），每行/逗号/空白分隔。
    pub env_refs: String,
    /// 工具白名单，每行/逗号/空白分隔；空表示全部。
    pub enabled_tools: String,
    /// 工具黑名单，每行/逗号/空白分隔。
    pub disabled_tools: String,
    /// 是否启用。
    pub enabled: bool,
    /// `requestTimeoutMs` 原始值；空表示使用网关默认值。
    pub request_timeout_ms: String,
    /// `callTimeoutMs` 原始值。
    pub call_timeout_ms: String,
    /// `shutdownTimeoutMs` 原始值。
    pub shutdown_timeout_ms: String,
    /// `maxFrameBytes` 原始值。
    pub max_frame_bytes: String,
    /// `maxTotalOutputBytes` 原始值。
    pub max_total_output_bytes: String,
    /// `maxInFlight` 原始值。
    pub max_in_flight: String,
    /// `maxToolsListPages` 原始值。
    pub max_tools_list_pages: String,
    /// `maxTools` 原始值。
    pub max_tools: String,
    /// `maxResultChars` 原始值。
    pub max_result_chars: String,
}

impl McpFormValues {
    /// 把一条已存在的 server 视图还原成表单值（编辑时预填所有字段）。
    pub fn from_server(server: &McpServer) -> Self {
        fn shown(value: u64) -> String {
            value.to_string()
        }
        Self {
            id: server.id.clone(),
            program: server.program.clone(),
            args: server.args.join("\n"),
            env_refs: server.env.join("\n"),
            enabled_tools: server.enabled_tools.join("\n"),
            disabled_tools: server.disabled_tools.join("\n"),
            enabled: server.enabled,
            request_timeout_ms: shown(server.request_timeout_ms),
            call_timeout_ms: shown(server.call_timeout_ms),
            shutdown_timeout_ms: shown(server.shutdown_timeout_ms),
            max_frame_bytes: shown(server.max_frame_bytes),
            max_total_output_bytes: shown(server.max_total_output_bytes),
            max_in_flight: shown(server.max_in_flight),
            max_tools_list_pages: shown(server.max_tools_list_pages),
            max_tools: shown(server.max_tools),
            max_result_chars: shown(server.max_result_chars),
        }
    }
}

fn split_list(raw: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for item in raw.split(|ch: char| {
        ch == '\n' || ch == '\r' || ch == ',' || ch == ';' || ch == ' ' || ch == '\t'
    }) {
        let item = item.trim();
        if !item.is_empty() && !seen.iter().any(|existing| existing == item) {
            seen.push(item.to_owned());
        }
    }
    seen
}

fn split_lines(raw: &str) -> Vec<String> {
    raw.split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_blocked_script(program: &str) -> bool {
    let file = program
        .rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(program);
    let Some((_, extension)) = file.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "bat" | "cmd" | "ps1" | "vbs" | "js" | "wsf" | "sh" | "bash" | "zsh" | "fish"
    )
}

/// 与平台无关的绝对路径判断：`/…`、`X:/…`、`X:\…` 或 UNC `\\server\share`。
fn is_absolute_program(program: &str) -> bool {
    if program.starts_with('/') || program.starts_with("\\\\") {
        return true;
    }
    let bytes = program.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn parse_limit(raw: &str) -> Result<Option<u64>, McpFormProblem> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse::<u64>() {
        Ok(value) if value > 0 => Ok(Some(value)),
        _ => Err(McpFormProblem::Number),
    }
}

/// 把表单值构建成 `POST` / `PUT` 的请求体。
///
/// `approval_policy` 永远是 `Some(RequireForAll)`：这是唯一的有效策略，服务端也会把
/// 历史值归一化为它。数值字段留空时保持 `None`，由网关填入默认值。
pub fn build_mcp_server_input(values: &McpFormValues) -> Result<McpServerInput, McpFormProblem> {
    let id = values.id.trim();
    if !is_valid_mcp_server_id(id) {
        return Err(McpFormProblem::ServerId);
    }
    let program = values.program.trim();
    if program.is_empty() {
        return Err(McpFormProblem::ProgramEmpty);
    }
    if program.chars().count() > chiron_client::MCP_PROGRAM_MAX_CHARS {
        return Err(McpFormProblem::ProgramTooLong);
    }
    if !is_absolute_program(program) {
        return Err(McpFormProblem::ProgramNotAbsolute);
    }
    if is_blocked_script(program) {
        return Err(McpFormProblem::ProgramScript);
    }
    let env = split_list(&values.env_refs);
    if env.iter().any(|name| !is_valid_mcp_env_name(name)) {
        return Err(McpFormProblem::EnvNotName);
    }
    let enabled_tools = split_list(&values.enabled_tools);
    let disabled_tools = split_list(&values.disabled_tools);
    if enabled_tools
        .iter()
        .chain(disabled_tools.iter())
        .any(|name| !is_valid_mcp_tool_name(name))
    {
        return Err(McpFormProblem::ToolName);
    }
    Ok(McpServerInput {
        id: Some(id.to_owned()),
        program: program.to_owned(),
        args: split_lines(&values.args),
        env,
        enabled: values.enabled,
        enabled_tools,
        disabled_tools,
        approval_policy: Some(McpApprovalPolicy::RequireForAll),
        request_timeout_ms: parse_limit(&values.request_timeout_ms)?,
        call_timeout_ms: parse_limit(&values.call_timeout_ms)?,
        shutdown_timeout_ms: parse_limit(&values.shutdown_timeout_ms)?,
        max_frame_bytes: parse_limit(&values.max_frame_bytes)?,
        max_total_output_bytes: parse_limit(&values.max_total_output_bytes)?,
        max_in_flight: parse_limit(&values.max_in_flight)?,
        max_tools_list_pages: parse_limit(&values.max_tools_list_pages)?,
        max_tools: parse_limit(&values.max_tools)?,
        max_result_chars: parse_limit(&values.max_result_chars)?,
    })
}

// ---------------------------------------------------------------------------
// 文案（页面内 zh-CN / en-US / ar 小表，不改共享 i18n.rs）
// ---------------------------------------------------------------------------

struct McpCopy {
    title: &'static str,
    subtitle: &'static str,
    admin: &'static str,
    refresh: &'static str,
    add: &'static str,
    loading: &'static str,
    empty_title: &'static str,
    empty_body: &'static str,
    retry: &'static str,
    auth_title: &'static str,
    auth_body: &'static str,
    error_title: &'static str,
    err_bad_request: &'static str,
    err_forbidden: &'static str,
    err_not_found: &'static str,
    err_conflict: &'static str,
    err_service_unavailable: &'static str,
    err_unavailable: &'static str,
    err_invalid_response: &'static str,
    err_unsupported: &'static str,
    err_unknown: &'static str,
    enabled: &'static str,
    disabled: &'static str,
    approval_label: &'static str,
    approval_value: &'static str,
    approval_note: &'static str,
    not_checked: &'static str,
    error_label: &'static str,
    edit: &'static str,
    delete: &'static str,
    confirm_delete: &'static str,
    delete_prompt: &'static str,
    cancel: &'static str,
    health: &'static str,
    tools: &'static str,
    working: &'static str,
    program_label: &'static str,
    env_label: &'static str,
    env_empty: &'static str,
    create_title: &'static str,
    edit_title: &'static str,
    id_label: &'static str,
    id_placeholder: &'static str,
    program_placeholder: &'static str,
    args_label: &'static str,
    args_placeholder: &'static str,
    env_placeholder: &'static str,
    enabled_tools_label: &'static str,
    disabled_tools_label: &'static str,
    tools_list_placeholder: &'static str,
    enabled_field: &'static str,
    timeout_section: &'static str,
    limit_section: &'static str,
    request_timeout: &'static str,
    call_timeout: &'static str,
    shutdown_timeout: &'static str,
    max_frame_bytes: &'static str,
    max_total_output_bytes: &'static str,
    max_in_flight: &'static str,
    max_tools_list_pages: &'static str,
    max_tools: &'static str,
    max_result_chars: &'static str,
    default_hint: &'static str,
    save: &'static str,
    saving: &'static str,
    cancel_edit: &'static str,
    problem_server_id: &'static str,
    problem_program_empty: &'static str,
    problem_program_not_absolute: &'static str,
    problem_program_too_long: &'static str,
    problem_program_script: &'static str,
    problem_env_not_name: &'static str,
    problem_tool_name: &'static str,
    problem_number: &'static str,
    tools_panel_title: &'static str,
    tools_empty: &'static str,
    tools_schema: &'static str,
    tool_read_only: &'static str,
    tool_destructive: &'static str,
    tool_approval_required: &'static str,
    tool_approval_not_required: &'static str,
    tool_pref_note: &'static str,
    phase_unknown_prefix: &'static str,
}

const COPY_ZH: McpCopy = McpCopy {
    title: "MCP 服务器",
    subtitle: "管理员配置真实的 MCP server：保存配置、检查健康并发现工具。配置按租户保存在网关；环境变量只保存名称，值永不经过本页。",
    admin: "管理员",
    refresh: "刷新",
    add: "添加服务器",
    loading: "正在读取 MCP 服务器…",
    empty_title: "还没有 MCP 服务器",
    empty_body: "当前租户没有配置任何 MCP server。点击“添加服务器”填写可执行程序的绝对路径与参数。",
    retry: "重试",
    auth_title: "需要登录",
    auth_body: "会话缺失或已过期，请重新登录后管理 MCP 服务器。",
    error_title: "无法读取 MCP 服务器",
    err_bad_request: "HTTP 400：配置被网关拒绝。请检查 id、程序绝对路径、环境变量名称与超时/上限范围。",
    err_forbidden: "HTTP 403：当前会话没有管理员写权限（admin:write），或使用了 API Key。MCP 管理仅对管理员开放登录会话。",
    err_not_found: "HTTP 404：该 MCP 服务器不存在，或属于其他租户。",
    err_conflict: "HTTP 409：服务器 id 已存在，或当前租户的 MCP 服务器数量已达上限。",
    err_service_unavailable: "HTTP 503：网关未注入 MCP 存储，暂时无法管理 MCP 服务器。",
    err_unavailable: "网关或网络暂时不可用，未能完成 MCP 请求。",
    err_invalid_response: "网关返回了不符合契约的 MCP 响应，已拒绝渲染半真半假的状态。",
    err_unsupported: "当前客户端或构建不支持 MCP 管理接口。",
    err_unknown: "未知错误，MCP 请求未完成。",
    enabled: "已启用",
    disabled: "已停用",
    approval_label: "审批策略",
    approval_value: "require_for_all",
    approval_note: "服务端强制 require_for_all：每次 MCP 调用都需要审批，服务端 readOnlyHint 不参与豁免；历史值 allow_annotated_read_only 会被归一化为 require_for_all。",
    not_checked: "未检查",
    error_label: "错误",
    edit: "编辑",
    delete: "删除",
    confirm_delete: "确认删除",
    delete_prompt: "删除后不可恢复，网关会真实删除该配置并写入审计。",
    cancel: "取消",
    health: "健康检查",
    tools: "发现工具",
    working: "处理中…",
    program_label: "程序",
    env_label: "环境变量引用（envRefs）",
    env_empty: "无",
    create_title: "添加 MCP 服务器",
    edit_title: "编辑 MCP 服务器",
    id_label: "服务器 ID",
    id_placeholder: "例如 docs（小写字母、数字、- 或 _）",
    program_placeholder: "可执行文件的绝对路径，例如 /usr/local/bin/mcp-server 或 C:\\Tools\\mcp-server.exe",
    args_label: "参数（每行一个）",
    args_placeholder: "--stdio",
    env_placeholder: "环境变量名称，每行一个，例如 DOCS_TOKEN（不要填值）",
    enabled_tools_label: "允许的工具 enabledTools（每行或逗号分隔，留空表示全部）",
    disabled_tools_label: "禁用的工具 disabledTools（每行或逗号分隔）",
    tools_list_placeholder: "工具名，每行一个",
    enabled_field: "启用该服务器",
    timeout_section: "超时（毫秒；留空使用网关默认值）",
    limit_section: "上限（留空使用网关默认值）",
    request_timeout: "requestTimeoutMs",
    call_timeout: "callTimeoutMs",
    shutdown_timeout: "shutdownTimeoutMs",
    max_frame_bytes: "maxFrameBytes",
    max_total_output_bytes: "maxTotalOutputBytes",
    max_in_flight: "maxInFlight",
    max_tools_list_pages: "maxToolsListPages",
    max_tools: "maxTools",
    max_result_chars: "maxResultChars",
    default_hint: "网关默认值",
    save: "保存",
    saving: "保存中…",
    cancel_edit: "取消",
    problem_server_id: "服务器 ID 需为 1–32 位小写字母、数字、- 或 _，且以字母或数字开头。",
    problem_program_empty: "请填写可执行程序的路径。",
    problem_program_not_absolute: "程序必须是绝对路径（例如 /usr/local/bin/server 或 C:\\Tools\\server.exe）。",
    problem_program_too_long: "程序路径过长（最多 4096 个字符）。",
    problem_program_script: "网关禁止直接运行脚本文件（bat/cmd/ps1/vbs/js/wsf/sh/bash/zsh/fish），请填写可执行程序。",
    problem_env_not_name: "环境变量引用只能填写变量名称（如 DOCS_TOKEN），不能填写变量值；每行一个名称。",
    problem_tool_name: "工具名只能包含字母、数字、- 和 _（每个最多 128 个字符）。",
    problem_number: "超时与上限必须是正整数；留空表示使用网关默认值。",
    tools_panel_title: "已发现工具",
    tools_empty: "未发现工具（服务器可能未启用、不可用或没有允许的工具）。",
    tools_schema: "输入 Schema（来自服务端 tools/list）",
    tool_read_only: "只读提示",
    tool_destructive: "破坏性提示",
    tool_approval_required: "调用需要审批",
    tool_approval_not_required: "无需审批",
    tool_pref_note: "工具启停：在页面下方的工具列表里启停 use_mcp 或 mcp:<server>/<tool>；停用后模型看不到该工具。",
    phase_unknown_prefix: "未知阶段：",
};

const COPY_EN: McpCopy = McpCopy {
    title: "MCP servers",
    subtitle: "Admin-managed MCP servers: save configurations, check real health and discover tools. Configurations are stored per tenant in the gateway; only environment variable names are stored, values never pass through this page.",
    admin: "Admin",
    refresh: "Refresh",
    add: "Add server",
    loading: "Loading MCP servers…",
    empty_title: "No MCP servers yet",
    empty_body: "This tenant has no MCP server configured. Use “Add server” to enter an executable's absolute path and arguments.",
    retry: "Retry",
    auth_title: "Sign in required",
    auth_body: "The session is missing or expired. Sign in again to manage MCP servers.",
    error_title: "Could not load MCP servers",
    err_bad_request: "HTTP 400: the gateway rejected the configuration. Check the id, absolute program path, environment variable names and timeout/limit ranges.",
    err_forbidden: "HTTP 403: this session lacks admin write permission (admin:write), or it is an API key. MCP management is only available to interactive admin sessions.",
    err_not_found: "HTTP 404: this MCP server does not exist or belongs to another tenant.",
    err_conflict: "HTTP 409: the server id already exists, or this tenant reached its MCP server limit.",
    err_service_unavailable: "HTTP 503: the gateway has no MCP store injected; MCP servers cannot be managed right now.",
    err_unavailable: "The gateway or network is temporarily unavailable; the MCP request did not complete.",
    err_invalid_response: "The gateway returned an MCP response that does not match the contract; no half-true state is rendered.",
    err_unsupported: "This client or build does not support the MCP management API.",
    err_unknown: "Unknown error; the MCP request did not complete.",
    enabled: "Enabled",
    disabled: "Disabled",
    approval_label: "Approval policy",
    approval_value: "require_for_all",
    approval_note: "The server enforces require_for_all: every MCP call requires approval, server readOnlyHint values never exempt a call, and the legacy allow_annotated_read_only value is normalized to require_for_all.",
    not_checked: "Not checked",
    error_label: "Error",
    edit: "Edit",
    delete: "Delete",
    confirm_delete: "Confirm delete",
    delete_prompt: "Deletion is permanent: the gateway really removes the configuration and records an audit event.",
    cancel: "Cancel",
    health: "Health check",
    tools: "Discover tools",
    working: "Working…",
    program_label: "Program",
    env_label: "Environment refs (envRefs)",
    env_empty: "None",
    create_title: "Add MCP server",
    edit_title: "Edit MCP server",
    id_label: "Server ID",
    id_placeholder: "e.g. docs (lowercase letters, digits, - or _)",
    program_placeholder: "Absolute path to an executable, e.g. /usr/local/bin/mcp-server or C:\\Tools\\mcp-server.exe",
    args_label: "Arguments (one per line)",
    args_placeholder: "--stdio",
    env_placeholder: "Environment variable names, one per line, e.g. DOCS_TOKEN (never values)",
    enabled_tools_label: "enabledTools (one per line or comma separated; empty means all)",
    disabled_tools_label: "disabledTools (one per line or comma separated)",
    tools_list_placeholder: "Tool names, one per line",
    enabled_field: "Enable this server",
    timeout_section: "Timeouts (milliseconds; leave blank for gateway defaults)",
    limit_section: "Limits (leave blank for gateway defaults)",
    request_timeout: "requestTimeoutMs",
    call_timeout: "callTimeoutMs",
    shutdown_timeout: "shutdownTimeoutMs",
    max_frame_bytes: "maxFrameBytes",
    max_total_output_bytes: "maxTotalOutputBytes",
    max_in_flight: "maxInFlight",
    max_tools_list_pages: "maxToolsListPages",
    max_tools: "maxTools",
    max_result_chars: "maxResultChars",
    default_hint: "Gateway default",
    save: "Save",
    saving: "Saving…",
    cancel_edit: "Cancel",
    problem_server_id: "Server ID must be 1–32 lowercase letters, digits, - or _, starting with a letter or digit.",
    problem_program_empty: "Enter the executable path.",
    problem_program_not_absolute: "The program must be an absolute path (e.g. /usr/local/bin/server or C:\\Tools\\server.exe).",
    problem_program_too_long: "The program path is too long (at most 4096 characters).",
    problem_program_script: "The gateway forbids running script files directly (bat/cmd/ps1/vbs/js/wsf/sh/bash/zsh/fish); enter an executable instead.",
    problem_env_not_name: "Environment refs must be variable names only (e.g. DOCS_TOKEN), never values; one name per line.",
    problem_tool_name: "Tool names may contain only letters, digits, - and _ (at most 128 characters each).",
    problem_number: "Timeouts and limits must be positive integers; leave blank to use gateway defaults.",
    tools_panel_title: "Discovered tools",
    tools_empty: "No tools discovered (the server may be disabled, unavailable, or have no allowed tools).",
    tools_schema: "Input schema (from the server's tools/list)",
    tool_read_only: "Read-only hint",
    tool_destructive: "Destructive hint",
    tool_approval_required: "Call requires approval",
    tool_approval_not_required: "No approval required",
    tool_pref_note: "Tool toggles: enable or disable use_mcp or mcp:<server>/<tool> in the tool list below; a disabled tool is hidden from the model.",
    phase_unknown_prefix: "Unknown phase: ",
};

const COPY_AR: McpCopy = McpCopy {
    title: "خوادم MCP",
    subtitle: "إدارة حقيقية لخوادم MCP من قبل المسؤول: حفظ الإعدادات وفحص الحالة واكتشاف الأدوات. تُحفظ الإعدادات لكل مستأجر في البوابة؛ تُخزَّن أسماء متغيرات البيئة فقط ولا تمر القيم عبر هذه الصفحة.",
    admin: "مسؤول",
    refresh: "تحديث",
    add: "إضافة خادم",
    loading: "جارٍ تحميل خوادم MCP…",
    empty_title: "لا توجد خوادم MCP بعد",
    empty_body: "لم يُضبط أي خادم MCP لهذا المستأجر. استخدم «إضافة خادم» لإدخال المسار المطلق للملف التنفيذي والمعاملات.",
    retry: "إعادة المحاولة",
    auth_title: "يلزم تسجيل الدخول",
    auth_body: "الجلسة مفقودة أو منتهية. سجّل الدخول مجددًا لإدارة خوادم MCP.",
    error_title: "تعذّر تحميل خوادم MCP",
    err_bad_request: "HTTP 400: رفضت البوابة الإعداد. تحقق من المعرّف والمسار المطلق للبرنامج وأسماء متغيرات البيئة ونطاقات المهلة والحدود.",
    err_forbidden: "HTTP 403: لا تملك الجلسة صلاحية كتابة المسؤول (admin:write) أو أنك تستخدم مفتاح API. إدارة MCP متاحة لجلسات المسؤول التفاعلية فقط.",
    err_not_found: "HTTP 404: خادم MCP هذا غير موجود أو يخص مستأجرًا آخر.",
    err_conflict: "HTTP 409: معرّف الخادم موجود مسبقًا أو بلغ المستأجر الحد الأقصى لخوادم MCP.",
    err_service_unavailable: "HTTP 503: لم تُزوَّد البوابة بمخزن MCP، لذا يتعذّر إدارة الخوادم حاليًا.",
    err_unavailable: "البوابة أو الشبكة غير متاحة مؤقتًا؛ لم يكتمل طلب MCP.",
    err_invalid_response: "أعادت البوابة استجابة MCP لا تطابق العقد؛ لم تُعرض حالة ناقصة.",
    err_unsupported: "هذا العميل أو البناء لا يدعم واجهة إدارة MCP.",
    err_unknown: "خطأ غير معروف؛ لم يكتمل طلب MCP.",
    enabled: "مفعّل",
    disabled: "معطّل",
    approval_label: "سياسة الموافقة",
    approval_value: "require_for_all",
    approval_note: "تفرض البوابة require_for_all: كل نداء MCP يحتاج موافقة، وتلميحات readOnlyHint من الخادم لا تعفي من الموافقة، وتُطبَّع القيمة القديمة allow_annotated_read_only إلى require_for_all.",
    not_checked: "لم يُفحص",
    error_label: "الخطأ",
    edit: "تعديل",
    delete: "حذف",
    confirm_delete: "تأكيد الحذف",
    delete_prompt: "الحذف نهائي: تحذف البوابة الإعداد فعليًا وتسجّل حدث تدقيق.",
    cancel: "إلغاء",
    health: "فحص الحالة",
    tools: "اكتشاف الأدوات",
    working: "جارٍ العمل…",
    program_label: "البرنامج",
    env_label: "مراجع متغيرات البيئة (envRefs)",
    env_empty: "لا شيء",
    create_title: "إضافة خادم MCP",
    edit_title: "تعديل خادم MCP",
    id_label: "معرّف الخادم",
    id_placeholder: "مثل docs (أحرف لاتينية صغيرة وأرقام و- أو _)",
    program_placeholder: "مسار مطلق لملف تنفيذي، مثل /usr/local/bin/mcp-server أو C:\\Tools\\mcp-server.exe",
    args_label: "المعاملات (واحد في كل سطر)",
    args_placeholder: "--stdio",
    env_placeholder: "أسماء متغيرات البيئة، اسم في كل سطر، مثل DOCS_TOKEN (دون قيم)",
    enabled_tools_label: "enabledTools (سطر لكل أداة أو بفواصل؛ فارغ يعني الكل)",
    disabled_tools_label: "disabledTools (سطر لكل أداة أو بفواصل)",
    tools_list_placeholder: "أسماء الأدوات، اسم في كل سطر",
    enabled_field: "تفعيل هذا الخادم",
    timeout_section: "المهلات (بالملي ثانية؛ اتركه فارغًا للقيم الافتراضية)",
    limit_section: "الحدود (اتركها فارغة للقيم الافتراضية)",
    request_timeout: "requestTimeoutMs",
    call_timeout: "callTimeoutMs",
    shutdown_timeout: "shutdownTimeoutMs",
    max_frame_bytes: "maxFrameBytes",
    max_total_output_bytes: "maxTotalOutputBytes",
    max_in_flight: "maxInFlight",
    max_tools_list_pages: "maxToolsListPages",
    max_tools: "maxTools",
    max_result_chars: "maxResultChars",
    default_hint: "افتراضي البوابة",
    save: "حفظ",
    saving: "جارٍ الحفظ…",
    cancel_edit: "إلغاء",
    problem_server_id: "يجب أن يكون معرّف الخادم من 1 إلى 32 حرفًا لاتينيًا صغيرًا أو رقمًا أو - أو _، ويبدأ بحرف أو رقم.",
    problem_program_empty: "أدخل مسار الملف التنفيذي.",
    problem_program_not_absolute: "يجب أن يكون البرنامج مسارًا مطلقًا (مثل /usr/local/bin/server أو C:\\Tools\\server.exe).",
    problem_program_too_long: "مسار البرنامج طويل جدًا (4096 حرفًا كحد أقصى).",
    problem_program_script: "تمنع البوابة تشغيل ملفات السكربت مباشرة (bat/cmd/ps1/vbs/js/wsf/sh/bash/zsh/fish)؛ أدخل ملفًا تنفيذيًا.",
    problem_env_not_name: "يجب أن تحتوي مراجع متغيرات البيئة على الأسماء فقط (مثل DOCS_TOKEN) وليس القيم؛ اسم واحد في كل سطر.",
    problem_tool_name: "أسماء الأدوات تقبل الأحرف اللاتينية والأرقام و- و_ فقط (128 حرفًا كحد أقصى).",
    problem_number: "يجب أن تكون المهلات والحدود أعدادًا صحيحة موجبة؛ اتركها فارغة لاستخدام القيم الافتراضية.",
    tools_panel_title: "الأدوات المكتشفة",
    tools_empty: "لم تُكتشف أدوات (قد يكون الخادم معطّلًا أو غير متاح أو بلا أدوات مسموحة).",
    tools_schema: "مخطط الإدخال (من tools/list لدى الخادم)",
    tool_read_only: "تلميح للقراءة فقط",
    tool_destructive: "تلميح تدميري",
    tool_approval_required: "النداء يحتاج موافقة",
    tool_approval_not_required: "لا يحتاج موافقة",
    tool_pref_note: "تفعيل الأدوات: فعّل أو عطّل use_mcp أو mcp:<server>/<tool> في قائمة الأدوات أدناه؛ الأداة المعطّلة لا يراها النموذج.",
    phase_unknown_prefix: "مرحلة غير معروفة: ",
};

fn copy(lang: Lang) -> &'static McpCopy {
    match lang {
        Lang::ZhCn => &COPY_ZH,
        Lang::EnUs => &COPY_EN,
        Lang::Ar => &COPY_AR,
    }
}

fn error_text(copy: &McpCopy, error: McpUiError) -> &'static str {
    match error {
        McpUiError::Unauthenticated => copy.auth_body,
        McpUiError::BadRequest => copy.err_bad_request,
        McpUiError::Forbidden => copy.err_forbidden,
        McpUiError::NotFound => copy.err_not_found,
        McpUiError::Conflict => copy.err_conflict,
        McpUiError::ServiceUnavailable => copy.err_service_unavailable,
        McpUiError::Unavailable => copy.err_unavailable,
        McpUiError::InvalidResponse => copy.err_invalid_response,
        McpUiError::Unsupported => copy.err_unsupported,
        McpUiError::Unknown => copy.err_unknown,
    }
}

fn error_icon(error: McpUiError) -> IconKind {
    match error {
        McpUiError::Unauthenticated => IconKind::User,
        McpUiError::BadRequest => IconKind::CircleAlert,
        McpUiError::Forbidden => IconKind::CircleX,
        McpUiError::NotFound => IconKind::Search,
        McpUiError::Conflict => IconKind::CircleAlert,
        McpUiError::ServiceUnavailable | McpUiError::Unavailable => IconKind::TriangleAlert,
        McpUiError::InvalidResponse => IconKind::Info,
        McpUiError::Unsupported => IconKind::Info,
        McpUiError::Unknown => IconKind::CircleHelp,
    }
}

fn problem_text(copy: &McpCopy, problem: McpFormProblem) -> &'static str {
    match problem {
        McpFormProblem::ServerId => copy.problem_server_id,
        McpFormProblem::ProgramEmpty => copy.problem_program_empty,
        McpFormProblem::ProgramNotAbsolute => copy.problem_program_not_absolute,
        McpFormProblem::ProgramTooLong => copy.problem_program_too_long,
        McpFormProblem::ProgramScript => copy.problem_program_script,
        McpFormProblem::EnvNotName => copy.problem_env_not_name,
        McpFormProblem::ToolName => copy.problem_tool_name,
        McpFormProblem::Number => copy.problem_number,
    }
}

/// 真实阶段的本地化展示：已知阶段用稳定词，未知阶段保留网关原始字符串。
fn phase_label(copy: &McpCopy, phase: &McpServerPhase) -> String {
    match phase {
        McpServerPhase::Disabled => copy.disabled.to_owned(),
        McpServerPhase::Idle => "idle".to_owned(),
        McpServerPhase::Running => "running".to_owned(),
        McpServerPhase::Unavailable => "unavailable".to_owned(),
        McpServerPhase::Stopped => "stopped".to_owned(),
        McpServerPhase::Shutdown => "shutdown".to_owned(),
        McpServerPhase::Unknown(raw) => format!("{}{raw}", copy.phase_unknown_prefix),
    }
}

fn phase_tone(phase: &McpServerPhase) -> (BadgeTone, IconKind) {
    match phase {
        McpServerPhase::Running => (BadgeTone::Success, IconKind::CircleCheck),
        McpServerPhase::Idle => (BadgeTone::Info, IconKind::Clock),
        McpServerPhase::Disabled => (BadgeTone::Quiet, IconKind::CircleX),
        McpServerPhase::Unavailable => (BadgeTone::Danger, IconKind::CircleX),
        McpServerPhase::Stopped | McpServerPhase::Shutdown => (BadgeTone::Neutral, IconKind::Stop),
        McpServerPhase::Unknown(_) => (BadgeTone::Warning, IconKind::CircleAlert),
    }
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// 列表加载阶段（独立于页面主清单）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpListPhase {
    /// 正在读取 `GET /v1/plugins/mcp`。
    Loading,
    /// 已真实加载（可能为空列表）。
    Ready,
    /// 401 / 无令牌。
    Unauthenticated,
    /// 加载失败（403、503、Unsupported 等）。
    Failed(McpUiError),
}

/// 在途动作（同一时刻只允许一个）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAction {
    /// 正在创建或更新。
    Saving,
    /// 正在删除某个 id。
    Deleting(String),
    /// 正在对某个 id 做健康检查（会触发真实懒发现）。
    CheckingHealth(String),
    /// 正在对某个 id 发现工具（会触发真实 `list_capabilities`）。
    DiscoveringTools(String),
}

/// 当前打开的表单：`id == None` 为创建，`Some(id)` 为编辑；`revision` 用于把服务器
/// 数据一次性填入输入框，避免每帧覆盖用户正在输入的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpEditor {
    /// 编辑中的 server id；`None` 表示创建。
    pub id: Option<String>,
    /// 每次打开递增。
    pub revision: u64,
}

/// 管理区可观察状态（不依赖 GPUI，可在无窗口测试中断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpState {
    /// 列表阶段。
    pub phase: McpListPhase,
    /// 最近一次成功加载的服务器列表（仅 `Ready` 时非空/有意义）。
    pub servers: Vec<McpServer>,
    /// 当前打开的表单。
    pub editor: Option<McpEditor>,
    /// 表单本地校验问题。
    pub form_problem: Option<McpFormProblem>,
    /// 等待二次确认删除的 id。
    pub pending_delete: Option<String>,
    /// 正在进行的动作。
    pub action: Option<McpAction>,
    /// 最近一次动作/加载失败的原因（下一次动作开始时清空）．
    pub action_error: Option<McpUiError>,
    /// 每个 server 最近观测到的真实 status/health。
    pub statuses: BTreeMap<String, McpServerStatus>,
    /// 每个 server 最近一次真实发现到的工具。
    pub tools: BTreeMap<String, McpServerTools>,
}

/// 控制器一次结果带来的副作用：通知宿主、重新拉列表、探测状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpEffect {
    /// 需要发给宿主的事件（仅 401 时存在）。
    pub event: Option<PluginsEvent>,
    /// 重新拉取列表（保存/删除成功后）。
    pub reload: bool,
    /// 新列表里需要逐个请求 `status` 的 server id。
    pub probe: Vec<String>,
}

/// MCP 管理区状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
///
/// `source` 为 `None` 时初始即 `Failed(Unsupported)`，不会发出请求，也不能编辑。
pub struct McpController {
    source: Option<Arc<dyn McpSource>>,
    phase: McpListPhase,
    servers: Vec<McpServer>,
    editor: Option<McpEditor>,
    editor_generation: u64,
    form_problem: Option<McpFormProblem>,
    pending_delete: Option<String>,
    action: Option<McpAction>,
    action_generation: u64,
    action_error: Option<McpUiError>,
    statuses: BTreeMap<String, McpServerStatus>,
    tools: BTreeMap<String, McpServerTools>,
    /// 在途的 `status` 快照探测（按 server id）；显式健康检查会把它挤出，旧结果被丢弃。
    probing: BTreeSet<String>,
    list_generation: u64,
    refreshing: bool,
}

impl McpController {
    /// 创建控制器：有 source 时初始 `Loading`，无 source 时立即 `Failed(Unsupported)`。
    pub fn new(source: Option<Arc<dyn McpSource>>) -> Self {
        let phase = if source.is_some() {
            McpListPhase::Loading
        } else {
            McpListPhase::Failed(McpUiError::Unsupported)
        };
        Self {
            source,
            phase,
            servers: Vec::new(),
            editor: None,
            editor_generation: 0,
            form_problem: None,
            pending_delete: None,
            action: None,
            action_generation: 0,
            action_error: None,
            statuses: BTreeMap::new(),
            tools: BTreeMap::new(),
            probing: BTreeSet::new(),
            list_generation: 0,
            refreshing: false,
        }
    }

    /// 数据源；没有 client 时为 `None`。
    pub fn source(&self) -> Option<&Arc<dyn McpSource>> {
        self.source.as_ref()
    }

    /// 当前列表阶段。
    pub fn phase(&self) -> &McpListPhase {
        &self.phase
    }

    /// 最近一次成功加载的服务器列表。
    pub fn servers(&self) -> &[McpServer] {
        &self.servers
    }

    /// 按 id 查找服务器。
    pub fn server(&self, id: &str) -> Option<&McpServer> {
        self.servers.iter().find(|server| server.id == id)
    }

    /// 当前打开的表单。
    pub fn editor(&self) -> Option<&McpEditor> {
        self.editor.as_ref()
    }

    /// 表单本地校验问题。
    pub fn form_problem(&self) -> Option<McpFormProblem> {
        self.form_problem
    }

    /// 等待二次确认删除的 id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.pending_delete.as_deref()
    }

    /// 正在进行的动作。
    pub fn action(&self) -> Option<&McpAction> {
        self.action.as_ref()
    }

    /// 最近一次失败原因。
    pub fn action_error(&self) -> Option<McpUiError> {
        self.action_error
    }

    /// 某个 server 最近观测到的真实 status/health。
    pub fn status(&self, id: &str) -> Option<&McpServerStatus> {
        self.statuses.get(id)
    }

    /// 某个 server 最近一次真实发现到的工具。
    pub fn tools(&self, id: &str) -> Option<&McpServerTools> {
        self.tools.get(id)
    }

    /// 当前是否正在读取列表或执行动作。
    pub fn is_busy(&self) -> bool {
        self.refreshing || self.action.is_some()
    }

    /// 是否可以管理（列表就绪、有数据源且没有在途动作）。
    pub fn can_manage(&self) -> bool {
        matches!(self.phase, McpListPhase::Ready) && self.source.is_some() && !self.is_busy()
    }

    /// 当前状态快照。
    pub fn state(&self) -> McpState {
        McpState {
            phase: self.phase.clone(),
            servers: self.servers.clone(),
            editor: self.editor.clone(),
            form_problem: self.form_problem,
            pending_delete: self.pending_delete.clone(),
            action: self.action.clone(),
            action_error: self.action_error,
            statuses: self.statuses.clone(),
            tools: self.tools.clone(),
        }
    }

    /// 开始读取/刷新列表；已有请求或动作在途时返回 `None`。
    ///
    /// 旧列表会被清空，避免刷新期间展示过期配置；表单、待确认删除与观测结果一并清空。
    pub fn begin_refresh(&mut self) -> Option<u64> {
        if self.source.is_none() || self.is_busy() {
            return None;
        }
        self.list_generation = self.list_generation.wrapping_add(1);
        self.refreshing = true;
        self.phase = McpListPhase::Loading;
        self.servers.clear();
        self.editor = None;
        self.form_problem = None;
        self.pending_delete = None;
        self.action_error = None;
        self.statuses.clear();
        self.tools.clear();
        self.probing.clear();
        Some(self.list_generation)
    }

    fn fail_unauthenticated(&mut self) -> McpEffect {
        self.phase = McpListPhase::Unauthenticated;
        self.servers.clear();
        self.editor = None;
        self.form_problem = None;
        self.pending_delete = None;
        self.action_error = None;
        self.statuses.clear();
        self.tools.clear();
        self.probing.clear();
        McpEffect {
            event: Some(PluginsEvent::Unauthenticated),
            reload: false,
            probe: Vec::new(),
        }
    }

    /// 收回一次列表加载结果；过期代数被丢弃。
    pub fn apply_list(
        &mut self,
        epoch: u64,
        result: Result<McpServerList, McpUiError>,
    ) -> McpEffect {
        if epoch != self.list_generation || !self.refreshing {
            return McpEffect::default();
        }
        self.refreshing = false;
        match result {
            Ok(list) => {
                let probe = list
                    .servers
                    .iter()
                    .map(|server| server.id.clone())
                    .collect();
                self.servers = list.servers;
                self.phase = McpListPhase::Ready;
                self.editor = None;
                self.form_problem = None;
                self.pending_delete = None;
                self.action_error = None;
                self.statuses.clear();
                self.tools.clear();
                self.probing.clear();
                McpEffect {
                    event: None,
                    reload: false,
                    probe,
                }
            }
            Err(error) if error.is_unauthenticated() => self.fail_unauthenticated(),
            Err(error) => {
                self.phase = McpListPhase::Failed(error);
                self.servers.clear();
                self.editor = None;
                self.form_problem = None;
                self.pending_delete = None;
                self.action_error = Some(error);
                self.statuses.clear();
                self.tools.clear();
                self.probing.clear();
                McpEffect::default()
            }
        }
    }

    /// 开始一个不触发连接的 `status` 快照探测。
    pub fn begin_status_probe(&mut self, id: &str) -> Option<u64> {
        if !self.can_manage() || !self.servers.iter().any(|server| server.id == id) {
            return None;
        }
        if !self.probing.insert(id.to_owned()) {
            return None;
        }
        Some(self.list_generation)
    }

    /// 收回一次 `status` 探测结果；列表已刷新或该 server 已被显式动作接管时丢弃。
    pub fn apply_status_probe(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<McpServerStatus, McpUiError>,
    ) -> Option<PluginsEvent> {
        if epoch != self.list_generation || !self.probing.remove(id) {
            return None;
        }
        match result {
            Ok(status) if status.id == id => {
                if self.servers.iter().any(|server| server.id == id) {
                    self.statuses.insert(id.to_owned(), status);
                }
                None
            }
            Ok(_) => None,
            Err(error) if error.is_unauthenticated() => {
                let _ = self.fail_unauthenticated();
                Some(PluginsEvent::Unauthenticated)
            }
            Err(_) => None,
        }
    }

    /// 打开“创建”表单；需要列表就绪且没有在途动作。
    pub fn open_create(&mut self) -> bool {
        if !self.can_manage() || self.editor.is_some() {
            return false;
        }
        self.editor_generation = self.editor_generation.wrapping_add(1);
        self.editor = Some(McpEditor {
            id: None,
            revision: self.editor_generation,
        });
        self.form_problem = None;
        self.action_error = None;
        self.pending_delete = None;
        true
    }

    /// 打开某个现有 server 的编辑表单。
    pub fn open_edit(&mut self, id: &str) -> bool {
        if !self.can_manage() || self.editor.is_some() || self.server(id).is_none() {
            return false;
        }
        self.editor_generation = self.editor_generation.wrapping_add(1);
        self.editor = Some(McpEditor {
            id: Some(id.to_owned()),
            revision: self.editor_generation,
        });
        self.form_problem = None;
        self.action_error = None;
        self.pending_delete = None;
        true
    }

    /// 关闭表单并清空表单问题（不影响已确认的列表）。
    pub fn close_editor(&mut self) {
        if self.action == Some(McpAction::Saving) {
            return;
        }
        self.editor = None;
        self.form_problem = None;
    }

    /// 记录或清除本地表单校验问题。
    pub fn set_form_problem(&mut self, problem: Option<McpFormProblem>) {
        self.form_problem = problem;
    }

    /// 开始保存（创建或更新由调用方根据 [`McpEditor::id`] 决定）。
    pub fn begin_save(&mut self) -> Option<u64> {
        if self.source.is_none()
            || self.editor.is_none()
            || self.phase != McpListPhase::Ready
            || self.is_busy()
            || self.pending_delete.is_some()
        {
            return None;
        }
        self.action_generation = self.action_generation.wrapping_add(1);
        self.action = Some(McpAction::Saving);
        self.form_problem = None;
        self.action_error = None;
        Some(self.action_generation)
    }

    fn take_saving(&mut self, epoch: u64) -> bool {
        if epoch != self.action_generation {
            return false;
        }
        if self.action != Some(McpAction::Saving) {
            return false;
        }
        self.action = None;
        true
    }

    /// 收回一次保存结果。
    ///
    /// 成功：更新内存中的列表（随后由 `reload` 再向网关确认），关闭表单。
    /// 401：清空并按事件通知宿主。其它失败：保留表单与已确认列表，只记录 `action_error`。
    pub fn apply_save(&mut self, epoch: u64, result: Result<McpServer, McpUiError>) -> McpEffect {
        if !self.take_saving(epoch) {
            return McpEffect::default();
        }
        match result {
            Ok(server) => {
                if let Some(existing) = self.servers.iter_mut().find(|item| item.id == server.id) {
                    *existing = server;
                } else {
                    self.servers.push(server);
                    self.servers.sort_by(|left, right| left.id.cmp(&right.id));
                }
                self.editor = None;
                self.form_problem = None;
                self.pending_delete = None;
                self.action_error = None;
                McpEffect {
                    event: None,
                    reload: true,
                    probe: Vec::new(),
                }
            }
            Err(error) if error.is_unauthenticated() => self.fail_unauthenticated(),
            Err(error) => {
                self.action_error = Some(error);
                McpEffect::default()
            }
        }
    }

    /// 进入待确认删除状态（第一次点击“删除”）。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if !self.can_manage() || self.server(id).is_none() {
            return false;
        }
        self.pending_delete = Some(id.to_owned());
        self.action_error = None;
        true
    }

    /// 取消待确认删除。
    pub fn cancel_delete(&mut self) {
        self.pending_delete = None;
    }

    /// 开始真实删除（确认点击）；必须与待确认的 id 一致。
    pub fn begin_delete(&mut self, id: &str) -> Option<u64> {
        if self.pending_delete.as_deref() != Some(id)
            || self.source.is_none()
            || self.phase != McpListPhase::Ready
            || self.is_busy()
        {
            return None;
        }
        self.action_generation = self.action_generation.wrapping_add(1);
        self.action = Some(McpAction::Deleting(id.to_owned()));
        self.action_error = None;
        Some(self.action_generation)
    }

    /// 收回一次删除结果。成功：移除并 `reload`；401：通知宿主；其它失败：保留列表并记录原因。
    pub fn apply_delete(&mut self, epoch: u64, result: Result<(), McpUiError>) -> McpEffect {
        if epoch != self.action_generation {
            return McpEffect::default();
        }
        let id = match self.action.take() {
            Some(McpAction::Deleting(id)) => id,
            other => {
                self.action = other;
                return McpEffect::default();
            }
        };
        match result {
            Ok(()) => {
                self.servers.retain(|server| server.id != id);
                self.statuses.remove(&id);
                self.tools.remove(&id);
                self.probing.remove(&id);
                self.pending_delete = None;
                self.action_error = None;
                McpEffect {
                    event: None,
                    reload: true,
                    probe: Vec::new(),
                }
            }
            Err(error) if error.is_unauthenticated() => self.fail_unauthenticated(),
            Err(error) => {
                self.pending_delete = None;
                self.action_error = Some(error);
                McpEffect::default()
            }
        }
    }

    /// 开始一次真实健康检查（会启动子进程并做懒发现）；先接管该 id 的在途快照探测。
    pub fn begin_health(&mut self, id: &str) -> Option<u64> {
        if !self.can_manage() || self.server(id).is_none() {
            return None;
        }
        self.probing.remove(id);
        self.action_generation = self.action_generation.wrapping_add(1);
        self.action = Some(McpAction::CheckingHealth(id.to_owned()));
        self.action_error = None;
        Some(self.action_generation)
    }

    /// 收回一次健康检查结果（`phase = unavailable` 仍是成功的真实观测）。
    pub fn apply_health(
        &mut self,
        epoch: u64,
        result: Result<McpServerStatus, McpUiError>,
    ) -> McpEffect {
        let id = match self.take_action(epoch, |action| match action {
            McpAction::CheckingHealth(id) => Some(id.clone()),
            _ => None,
        }) {
            Some(id) => id,
            None => return McpEffect::default(),
        };
        match result {
            Ok(status) if status.id == id => {
                self.statuses.insert(id, status);
                self.action_error = None;
            }
            Ok(_) => {
                self.action_error = Some(McpUiError::InvalidResponse);
            }
            Err(error) if error.is_unauthenticated() => return self.fail_unauthenticated(),
            Err(error) => {
                self.action_error = Some(error);
            }
        }
        McpEffect::default()
    }

    /// 开始一次真实工具发现。
    pub fn begin_tools(&mut self, id: &str) -> Option<u64> {
        if !self.can_manage() || self.server(id).is_none() {
            return None;
        }
        self.probing.remove(id);
        self.action_generation = self.action_generation.wrapping_add(1);
        self.action = Some(McpAction::DiscoveringTools(id.to_owned()));
        self.action_error = None;
        Some(self.action_generation)
    }

    /// 收回一次工具发现结果；同时把发现的 phase/error 记为最新状态。
    pub fn apply_tools(
        &mut self,
        epoch: u64,
        result: Result<McpServerTools, McpUiError>,
    ) -> McpEffect {
        let id = match self.take_action(epoch, |action| match action {
            McpAction::DiscoveringTools(id) => Some(id.clone()),
            _ => None,
        }) {
            Some(id) => id,
            None => return McpEffect::default(),
        };
        match result {
            Ok(tools) if tools.id == id => {
                self.statuses.insert(
                    id.clone(),
                    McpServerStatus {
                        id: tools.id.clone(),
                        phase: tools.phase.clone(),
                        error: tools.error.clone(),
                    },
                );
                self.tools.insert(id, tools);
                self.action_error = None;
            }
            Ok(_) => {
                self.action_error = Some(McpUiError::InvalidResponse);
            }
            Err(error) if error.is_unauthenticated() => return self.fail_unauthenticated(),
            Err(error) => {
                self.action_error = Some(error);
            }
        }
        McpEffect::default()
    }

    fn take_action(
        &mut self,
        epoch: u64,
        expected: impl FnOnce(&McpAction) -> Option<String>,
    ) -> Option<String> {
        if epoch != self.action_generation {
            return None;
        }
        let matched = self.action.as_ref().and_then(expected)?;
        self.action = None;
        Some(matched)
    }
}

// ---------------------------------------------------------------------------
// 表单输入绑定（把无窗口状态机接到真实 gpui-kit 输入控件）
// ---------------------------------------------------------------------------

/// 表单里的 9 个超时/上限数字字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericField {
    RequestTimeoutMs,
    CallTimeoutMs,
    ShutdownTimeoutMs,
    MaxFrameBytes,
    MaxTotalOutputBytes,
    MaxInFlight,
    MaxToolsListPages,
    MaxTools,
    MaxResultChars,
}

const NUMERIC_FIELDS: [NumericField; 9] = [
    NumericField::RequestTimeoutMs,
    NumericField::CallTimeoutMs,
    NumericField::ShutdownTimeoutMs,
    NumericField::MaxFrameBytes,
    NumericField::MaxTotalOutputBytes,
    NumericField::MaxInFlight,
    NumericField::MaxToolsListPages,
    NumericField::MaxTools,
    NumericField::MaxResultChars,
];

impl NumericField {
    fn id(self) -> &'static str {
        match self {
            Self::RequestTimeoutMs => "request-timeout-ms",
            Self::CallTimeoutMs => "call-timeout-ms",
            Self::ShutdownTimeoutMs => "shutdown-timeout-ms",
            Self::MaxFrameBytes => "max-frame-bytes",
            Self::MaxTotalOutputBytes => "max-total-output-bytes",
            Self::MaxInFlight => "max-in-flight",
            Self::MaxToolsListPages => "max-tools-list-pages",
            Self::MaxTools => "max-tools",
            Self::MaxResultChars => "max-result-chars",
        }
    }

    fn label(self, t: &McpCopy) -> &'static str {
        match self {
            Self::RequestTimeoutMs => t.request_timeout,
            Self::CallTimeoutMs => t.call_timeout,
            Self::ShutdownTimeoutMs => t.shutdown_timeout,
            Self::MaxFrameBytes => t.max_frame_bytes,
            Self::MaxTotalOutputBytes => t.max_total_output_bytes,
            Self::MaxInFlight => t.max_in_flight,
            Self::MaxToolsListPages => t.max_tools_list_pages,
            Self::MaxTools => t.max_tools,
            Self::MaxResultChars => t.max_result_chars,
        }
    }

    fn existing(self, server: &McpServer) -> u64 {
        match self {
            Self::RequestTimeoutMs => server.request_timeout_ms,
            Self::CallTimeoutMs => server.call_timeout_ms,
            Self::ShutdownTimeoutMs => server.shutdown_timeout_ms,
            Self::MaxFrameBytes => server.max_frame_bytes,
            Self::MaxTotalOutputBytes => server.max_total_output_bytes,
            Self::MaxInFlight => server.max_in_flight,
            Self::MaxToolsListPages => server.max_tools_list_pages,
            Self::MaxTools => server.max_tools,
            Self::MaxResultChars => server.max_result_chars,
        }
    }

    fn slot(self, values: &mut McpFormValues) -> &mut String {
        match self {
            Self::RequestTimeoutMs => &mut values.request_timeout_ms,
            Self::CallTimeoutMs => &mut values.call_timeout_ms,
            Self::ShutdownTimeoutMs => &mut values.shutdown_timeout_ms,
            Self::MaxFrameBytes => &mut values.max_frame_bytes,
            Self::MaxTotalOutputBytes => &mut values.max_total_output_bytes,
            Self::MaxInFlight => &mut values.max_in_flight,
            Self::MaxToolsListPages => &mut values.max_tools_list_pages,
            Self::MaxTools => &mut values.max_tools,
            Self::MaxResultChars => &mut values.max_result_chars,
        }
    }
}

/// MCP 管理区的 GPUI 输入框状态（挂在 [`PluginsPage`] 上，随页面一起创建/销毁）。
pub struct McpView {
    controller: McpController,
    id_input: Option<Entity<InputState>>,
    program_input: Option<Entity<InputState>>,
    args_input: Option<Entity<TextareaState>>,
    env_input: Option<Entity<TextareaState>>,
    enabled_tools_input: Option<Entity<TextareaState>>,
    disabled_tools_input: Option<Entity<TextareaState>>,
    numeric_inputs: [Option<Entity<InputState>>; 9],
    enabled: bool,
    filled_revision: Option<u64>,
    input_lang: Option<Lang>,
}

impl McpView {
    /// 用可选的 MCP 数据源创建视图；`None` 时显示真实的 Unsupported。
    pub fn new(source: Option<Arc<dyn McpSource>>) -> Self {
        Self {
            controller: McpController::new(source),
            id_input: None,
            program_input: None,
            args_input: None,
            env_input: None,
            enabled_tools_input: None,
            disabled_tools_input: None,
            numeric_inputs: std::array::from_fn(|_| None),
            enabled: true,
            filled_revision: None,
            input_lang: None,
        }
    }

    /// 只读控制器。
    pub fn controller(&self) -> &McpController {
        &self.controller
    }

    fn ensure_inputs(&mut self, lang: Lang, window: &mut Window, cx: &mut Context<PluginsPage>) {
        let t = copy(lang);
        if self.id_input.is_none() {
            self.id_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(t.id_placeholder)));
        }
        if self.program_input.is_none() {
            self.program_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(t.program_placeholder)));
        }
        if self.args_input.is_none() {
            self.args_input = Some(cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(t.args_placeholder)
                    .auto_grow(2, 8)
            }));
        }
        if self.env_input.is_none() {
            self.env_input = Some(cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(t.env_placeholder)
                    .auto_grow(2, 8)
            }));
        }
        if self.enabled_tools_input.is_none() {
            self.enabled_tools_input = Some(cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(t.tools_list_placeholder)
                    .auto_grow(2, 8)
            }));
        }
        if self.disabled_tools_input.is_none() {
            self.disabled_tools_input = Some(cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(t.tools_list_placeholder)
                    .auto_grow(2, 8)
            }));
        }
        for index in 0..NUMERIC_FIELDS.len() {
            if self.numeric_inputs[index].is_none() {
                self.numeric_inputs[index] =
                    Some(cx.new(|cx| InputState::new(window, cx).placeholder(t.default_hint)));
            }
        }
        if self.input_lang != Some(lang) {
            let placeholders: [(&Option<Entity<InputState>>, &'static str); 2] = [
                (&self.id_input, t.id_placeholder),
                (&self.program_input, t.program_placeholder),
            ];
            for (input, placeholder) in placeholders {
                if let Some(input) = input {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                }
            }
            let numeric_placeholder = t.default_hint;
            for input in &self.numeric_inputs {
                if let Some(input) = input {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(numeric_placeholder, window, cx)
                    });
                }
            }
            let textareas: [(&Option<Entity<TextareaState>>, &'static str); 4] = [
                (&self.args_input, t.args_placeholder),
                (&self.env_input, t.env_placeholder),
                (&self.enabled_tools_input, t.tools_list_placeholder),
                (&self.disabled_tools_input, t.tools_list_placeholder),
            ];
            for (input, placeholder) in textareas {
                if let Some(input) = input {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                }
            }
            self.input_lang = Some(lang);
        }
    }

    fn clear_inputs(&mut self, window: &mut Window, cx: &mut Context<PluginsPage>) {
        set_input_value(&self.id_input, "", window, cx);
        set_input_value(&self.program_input, "", window, cx);
        set_textarea_value(&self.args_input, "", window, cx);
        set_textarea_value(&self.env_input, "", window, cx);
        set_textarea_value(&self.enabled_tools_input, "", window, cx);
        set_textarea_value(&self.disabled_tools_input, "", window, cx);
        for input in &self.numeric_inputs {
            set_input_value(input, "", window, cx);
        }
        self.enabled = true;
    }

    fn fill_from_server(
        &mut self,
        server: &McpServer,
        window: &mut Window,
        cx: &mut Context<PluginsPage>,
    ) {
        set_input_value(&self.id_input, &server.id, window, cx);
        set_input_value(&self.program_input, &server.program, window, cx);
        set_textarea_value(&self.args_input, &server.args.join("\n"), window, cx);
        set_textarea_value(&self.env_input, &server.env.join("\n"), window, cx);
        set_textarea_value(
            &self.enabled_tools_input,
            &server.enabled_tools.join("\n"),
            window,
            cx,
        );
        set_textarea_value(
            &self.disabled_tools_input,
            &server.disabled_tools.join("\n"),
            window,
            cx,
        );
        for (index, field) in NUMERIC_FIELDS.iter().enumerate() {
            let value = field.existing(server).to_string();
            set_input_value(&self.numeric_inputs[index], &value, window, cx);
        }
        self.enabled = server.enabled;
    }

    fn form_values(&self, cx: &App) -> McpFormValues {
        let mut values = McpFormValues {
            id: input_text(&self.id_input, cx),
            program: input_text(&self.program_input, cx),
            args: textarea_text(&self.args_input, cx),
            env_refs: textarea_text(&self.env_input, cx),
            enabled_tools: textarea_text(&self.enabled_tools_input, cx),
            disabled_tools: textarea_text(&self.disabled_tools_input, cx),
            enabled: self.enabled,
            ..McpFormValues::default()
        };
        for (index, field) in NUMERIC_FIELDS.iter().enumerate() {
            *field.slot(&mut values) = input_text(&self.numeric_inputs[index], cx);
        }
        values
    }
}

fn input_text(input: &Option<Entity<InputState>>, cx: &App) -> String {
    input
        .as_ref()
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default()
}

fn textarea_text(input: &Option<Entity<TextareaState>>, cx: &App) -> String {
    input
        .as_ref()
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default()
}

fn set_input_value(
    input: &Option<Entity<InputState>>,
    value: &str,
    window: &mut Window,
    cx: &mut Context<PluginsPage>,
) {
    if let Some(input) = input {
        let value = value.to_owned();
        input.update(cx, |state, cx| state.set_value(value, window, cx));
    }
}

fn set_textarea_value(
    input: &Option<Entity<TextareaState>>,
    value: &str,
    window: &mut Window,
    cx: &mut Context<PluginsPage>,
) {
    if let Some(input) = input {
        let value = value.to_owned();
        input.update(cx, |state, cx| state.set_value(value, window, cx));
    }
}

fn schema_preview(tool: &McpTool) -> String {
    let pretty =
        serde_json::to_string_pretty(&tool.input_schema).unwrap_or_else(|_| "{}".to_owned());
    if pretty.chars().count() > 4000 {
        let mut truncated: String = pretty.chars().take(4000).collect();
        truncated.push('…');
        truncated
    } else {
        pretty
    }
}

// ---------------------------------------------------------------------------
// PluginsPage 上的 MCP 区：事件、异步接线与渲染
// ---------------------------------------------------------------------------

impl PluginsPage {
    /// MCP 管理区的状态快照（供测试与宿主读取）。
    pub fn mcp_state(&self) -> McpState {
        self.mcp.controller.state()
    }

    /// MCP 管理区的只读控制器。
    pub fn mcp_controller(&self) -> &McpController {
        &self.mcp.controller
    }

    /// 只在布局阶段调用：创建输入框并把编辑中的服务器一次性填入。
    pub(super) fn mcp_prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp.ensure_inputs(self.lang, window, cx);
        let editor = self.mcp.controller.editor().cloned();
        match editor {
            None => {
                self.mcp.filled_revision = None;
            }
            Some(editor) if self.mcp.filled_revision == Some(editor.revision) => {}
            Some(editor) => match editor.id.clone() {
                None => {
                    self.mcp.clear_inputs(window, cx);
                    self.mcp.filled_revision = Some(editor.revision);
                }
                Some(id) => {
                    let server = self.mcp.controller.server(&id).cloned();
                    match server {
                        Some(server) => {
                            self.mcp.fill_from_server(&server, window, cx);
                            self.mcp.filled_revision = Some(editor.revision);
                        }
                        None => {
                            // 列表变化后记录已不存在：关闭表单，避免编辑幽灵记录。
                            self.mcp.controller.close_editor();
                            self.mcp.filled_revision = None;
                            cx.notify();
                        }
                    }
                }
            },
        }
    }

    /// 重新读取 MCP 服务器列表；没有数据源或已有请求/动作在途时返回 `false`。
    pub(super) fn mcp_refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.mcp.controller.begin_refresh() else {
            return false;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return false;
        };
        self.mcp.filled_revision = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_servers()
                .await
                .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.mcp.controller.apply_list(epoch, result);
                page.mcp_apply_effect(effect, cx);
            });
        })
        .detach();
        true
    }

    fn mcp_apply_effect(&mut self, effect: McpEffect, cx: &mut Context<Self>) {
        if effect.event.is_some() {
            // MCP 管理区 401：整个会话已失效，主清单也切到未认证并清空。
            self.controller.mark_unauthenticated();
        }
        if let Some(event) = effect.event {
            cx.emit(event);
        }
        if effect.reload {
            let _ = self.mcp_refresh(cx);
        }
        for id in effect.probe {
            self.mcp_start_status_probe(id, cx);
        }
        cx.notify();
    }

    fn mcp_start_status_probe(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.mcp.controller.begin_status_probe(&id) else {
            return;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source
                .server_status(&id)
                .await
                .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.mcp.controller.apply_status_probe(epoch, &id, result) {
                    page.controller.mark_unauthenticated();
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn mcp_save(&mut self, cx: &mut Context<Self>) {
        let values = self.mcp.form_values(cx);
        let input = match build_mcp_server_input(&values) {
            Ok(input) => input,
            Err(problem) => {
                self.mcp.controller.set_form_problem(Some(problem));
                cx.notify();
                return;
            }
        };
        let editor_id = self
            .mcp
            .controller
            .editor()
            .and_then(|editor| editor.id.clone());
        let Some(epoch) = self.mcp.controller.begin_save() else {
            cx.notify();
            return;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match editor_id {
                Some(id) => {
                    // 路径 id 是权威来源：编辑时强制请求体 id 与路径一致。
                    let mut input = input;
                    input.id = Some(id.clone());
                    source.update_server(&id, &input).await
                }
                None => source.create_server(&input).await,
            }
            .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.mcp.controller.apply_save(epoch, result);
                page.mcp_apply_effect(effect, cx);
            });
        })
        .detach();
    }

    fn mcp_delete(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mcp.controller.pending_delete() != Some(id.as_str()) {
            if self.mcp.controller.request_delete(&id) {
                cx.notify();
            }
            return;
        }
        let Some(epoch) = self.mcp.controller.begin_delete(&id) else {
            cx.notify();
            return;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .delete_server(&id)
                .await
                .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.mcp.controller.apply_delete(epoch, result);
                page.mcp_apply_effect(effect, cx);
            });
        })
        .detach();
    }

    fn mcp_check_health(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.mcp.controller.begin_health(&id) else {
            cx.notify();
            return;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .server_health(&id)
                .await
                .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.mcp.controller.apply_health(epoch, result);
                page.mcp_apply_effect(effect, cx);
            });
        })
        .detach();
    }

    fn mcp_discover_tools(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.mcp.controller.begin_tools(&id) else {
            cx.notify();
            return;
        };
        let Some(source) = self.mcp.controller.source().cloned() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .server_tools(&id)
                .await
                .map_err(|error| McpUiError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.mcp.controller.apply_tools(epoch, result);
                page.mcp_apply_effect(effect, cx);
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 事件

    fn on_mcp_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.mcp_refresh(cx);
    }

    fn on_mcp_add_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.mcp.controller.open_create() {
            self.mcp.filled_revision = None;
        }
        cx.notify();
    }

    fn on_mcp_cancel_editor_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mcp.controller.close_editor();
        self.mcp.filled_revision = None;
        cx.notify();
    }

    fn on_mcp_toggle_enabled_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mcp.controller.editor().is_some()
            && self.mcp.controller.action() != Some(&McpAction::Saving)
        {
            self.mcp.enabled = !self.mcp.enabled;
        }
        cx.notify();
    }

    fn on_mcp_save_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.mcp_save(cx);
    }

    fn on_mcp_edit_click(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mcp.controller.open_edit(&id) {
            self.mcp.filled_revision = None;
        }
        cx.notify();
    }

    fn on_mcp_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.mcp_delete(id, cx);
    }

    fn on_mcp_cancel_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mcp.controller.pending_delete() == Some(id.as_str()) {
            self.mcp.controller.cancel_delete();
        }
        cx.notify();
    }

    fn on_mcp_health_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.mcp_check_health(id, cx);
    }

    fn on_mcp_tools_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.mcp_discover_tools(id, cx);
    }

    // ------------------------------------------------------------------ 渲染辅助

    fn mcp_input_slot(
        &self,
        input: &Option<Entity<InputState>>,
        label: &'static str,
        id: String,
        disabled: bool,
    ) -> AnyElement {
        match input {
            Some(input) => InputField::new(input, self.palette)
                .disabled(disabled)
                .aria_label(label)
                .accessibility_id(id)
                .into_any_element(),
            None => div().w_full().into_any_element(),
        }
    }

    fn mcp_textarea_slot(
        &self,
        input: &Option<Entity<TextareaState>>,
        label: &'static str,
        id: String,
        disabled: bool,
        min_height: f32,
    ) -> AnyElement {
        match input {
            Some(input) => TextareaField::new(input, self.palette)
                .disabled(disabled)
                .min_height(min_height)
                .aria_label(label)
                .accessibility_id(id)
                .into_any_element(),
            None => div().w_full().into_any_element(),
        }
    }

    fn mcp_field(&self, label: &'static str, slot: AnyElement) -> AnyElement {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_4))
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(self.palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(label),
            )
            .child(slot)
            .into_any_element()
    }

    fn mcp_panel(
        &self,
        icon: IconKind,
        title: &'static str,
        body: &'static str,
        show_retry: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_20))
            .rounded(px(DSH_RADIUS_XL))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                Icon::new(icon)
                    .size(22.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(body),
            )
            .when(show_retry, |this| {
                this.child(
                    Button::outline("mcp-retry", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(copy(lang).retry)
                        .on_click(cx.listener(Self::on_mcp_refresh_click)),
                )
            })
            .into_any_element()
    }

    fn mcp_banner(&self, error: McpUiError, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let t = copy(self.lang);
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div().flex_none().mt(px(1.0)).child(
                    Icon::new(IconKind::TriangleAlert)
                        .size(16.0)
                        .color(color(palette.accessible.warning)),
                ),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.warning)),
                    DSH_TYPE_SMALL,
                )
                .child(error_text(t, error)),
            )
            .into_any_element()
    }

    /// 管理区标题行、说明与按阶段切换的内容。
    pub(super) fn mcp_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.lang;
        let t = copy(lang);
        let state = self.mcp.controller.state();
        let has_source = self.mcp.controller.source().is_some();
        let busy = self.mcp.controller.is_busy();
        let can_add = self.mcp.controller.can_manage() && state.editor.is_none();

        let header = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_TITLE_M,
                        )
                        .child(t.title),
                    )
                    .child(
                        Badge::new(palette, t.admin)
                            .tone(BadgeTone::Info)
                            .icon(IconKind::User),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("mcp-refresh", palette, IconKind::Refresh, t.refresh)
                            .size(ButtonSize::Sm)
                            .disabled(busy || !has_source)
                            .on_click(cx.listener(Self::on_mcp_refresh_click)),
                    )
                    .child(
                        Button::primary("mcp-add", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Plus)
                            .label(t.add)
                            .disabled(!can_add)
                            .accessibility_id("mcp-add")
                            .on_click(cx.listener(Self::on_mcp_add_click)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(t.subtitle),
            );

        let body: AnyElement = match &state.phase {
            McpListPhase::Loading => {
                self.mcp_panel(IconKind::Spinner, t.loading, t.subtitle, false, cx)
            }
            McpListPhase::Unauthenticated => {
                self.mcp_panel(IconKind::User, t.auth_title, t.auth_body, has_source, cx)
            }
            McpListPhase::Failed(error) => self.mcp_panel(
                error_icon(*error),
                t.error_title,
                error_text(t, *error),
                *error != McpUiError::Unsupported && has_source,
                cx,
            ),
            McpListPhase::Ready => {
                let mut ready = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_10));
                if let Some(error) = state.action_error {
                    ready = ready.child(self.mcp_banner(error, cx));
                }
                if let Some(editor) = &state.editor {
                    ready = ready.child(self.mcp_editor(editor, &state, cx));
                }
                if state.servers.is_empty() {
                    ready = ready.child(
                        div()
                            .v_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(px(DSH_SPACE_6))
                            .p(px(DSH_SPACE_20))
                            .rounded(px(DSH_RADIUS_XL))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                Icon::new(IconKind::SquareTerminal)
                                    .size(22.0)
                                    .color(color(palette.label.tertiary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_center()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(t.empty_title),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_center()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.secondary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(t.empty_body),
                            )
                            .child(
                                Button::primary("mcp-empty-add", palette)
                                    .size(ButtonSize::Sm)
                                    .icon(IconKind::Plus)
                                    .label(t.add)
                                    .disabled(!can_add)
                                    .accessibility_id("mcp-empty-add")
                                    .on_click(cx.listener(Self::on_mcp_add_click)),
                            ),
                    );
                } else {
                    for server in &state.servers {
                        ready = ready.child(self.mcp_server_card(server, &state, cx));
                    }
                }
                ready.into_any_element()
            }
        };

        div()
            .id("plugins-mcp-section")
            .accessibility_id("plugins-mcp-section")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .pt(px(DSH_SPACE_6))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn mcp_editor(
        &self,
        editor: &McpEditor,
        state: &McpState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let lang = self.lang;
        let t = copy(lang);
        let saving = state.action == Some(McpAction::Saving);
        let busy = state.action.is_some();
        let is_edit = editor.id.is_some();
        let title = if is_edit {
            t.edit_title
        } else {
            t.create_title
        };
        let disabled = saving;

        let id_slot = self.mcp_input_slot(
            &self.mcp.id_input,
            t.id_label,
            "mcp-field-id".to_owned(),
            disabled || is_edit,
        );
        let program_slot = self.mcp_input_slot(
            &self.mcp.program_input,
            t.program_placeholder,
            "mcp-field-program".to_owned(),
            disabled,
        );
        let args_slot = self.mcp_textarea_slot(
            &self.mcp.args_input,
            t.args_label,
            "mcp-field-args".to_owned(),
            disabled,
            64.0,
        );
        let env_slot = self.mcp_textarea_slot(
            &self.mcp.env_input,
            t.env_placeholder,
            "mcp-field-env".to_owned(),
            disabled,
            64.0,
        );
        let enabled_tools_slot = self.mcp_textarea_slot(
            &self.mcp.enabled_tools_input,
            t.enabled_tools_label,
            "mcp-field-enabled-tools".to_owned(),
            disabled,
            56.0,
        );
        let disabled_tools_slot = self.mcp_textarea_slot(
            &self.mcp.disabled_tools_input,
            t.disabled_tools_label,
            "mcp-field-disabled-tools".to_owned(),
            disabled,
            56.0,
        );

        let enabled_button = Button::outline("mcp-enabled-toggle", palette)
            .size(ButtonSize::Sm)
            .icon(if self.mcp.enabled {
                IconKind::CircleCheck
            } else {
                IconKind::CircleX
            })
            .label(if self.mcp.enabled {
                t.enabled
            } else {
                t.disabled
            })
            .disabled(disabled)
            .accessibility_id("mcp-enabled-toggle")
            .on_click(cx.listener(Self::on_mcp_toggle_enabled_click));

        let approval_chip = div()
            .flex_row_dir(cx)
            .flex_none()
            .items_center()
            .gap(px(DSH_SPACE_6))
            .px(px(DSH_SPACE_10))
            .py(px(DSH_SPACE_6))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_1))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l4))
            .child(
                Icon::new(IconKind::Check)
                    .size(14.0)
                    .color(color(palette.accessible.success)),
            )
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(t.approval_value),
            )
            .child(
                Icon::new(IconKind::ChevronDown)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
            );

        let mut timeouts = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_start()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0();
        let mut limits = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_start()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0();
        for (index, field) in NUMERIC_FIELDS.iter().enumerate() {
            let label = field.label(t);
            let slot = self.mcp_input_slot(
                &self.mcp.numeric_inputs[index],
                label,
                format!("mcp-field-{}", field.id()),
                disabled,
            );
            let cell = div()
                .v_flex()
                .w(px(212.0))
                .min_w_0()
                .gap(px(DSH_SPACE_2))
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(label),
                )
                .child(slot);
            if index < 3 {
                timeouts = timeouts.child(cell);
            } else {
                limits = limits.child(cell);
            }
        }

        let problem_text: Option<&'static str> =
            state.form_problem.map(|problem| problem_text(t, problem));

        let save_button = if saving {
            Button::ghost("mcp-save", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(t.saving)
                .disabled(true)
        } else {
            Button::primary("mcp-save", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Check)
                .label(t.save)
                .disabled(busy)
                .accessibility_id("mcp-save")
                .on_click(cx.listener(Self::on_mcp_save_click))
        };
        let cancel_button = Button::outline("mcp-cancel-editor", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(t.cancel_edit)
            .disabled(saving)
            .accessibility_id("mcp-cancel-editor")
            .on_click(cx.listener(Self::on_mcp_cancel_editor_click));

        div()
            .id("mcp-editor")
            .accessibility_id("mcp-editor")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(title),
            )
            .child(self.mcp_field(t.id_label, id_slot))
            .child(self.mcp_field(t.program_label, program_slot))
            .child(self.mcp_field(t.args_label, args_slot))
            .child(self.mcp_field(t.env_label, env_slot))
            .child(self.mcp_field(t.enabled_tools_label, enabled_tools_slot))
            .child(self.mcp_field(t.disabled_tools_label, disabled_tools_slot))
            .child(
                div()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(t.enabled_field),
                    )
                    .child(enabled_button),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .flex_wrap()
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div().flex_none().text_color(color(palette.label.secondary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(t.approval_label),
                            )
                            .child(approval_chip),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(t.approval_note),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(t.timeout_section),
            )
            .child(timeouts)
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(t.limit_section),
            )
            .child(limits)
            .when_some(problem_text, |this, problem| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.warning)),
                        DSH_TYPE_SMALL,
                    )
                    .child(problem),
                )
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(save_button)
                    .child(cancel_button),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(t.env_placeholder),
            )
            .into_any_element()
    }

    fn mcp_server_card(
        &self,
        server: &McpServer,
        state: &McpState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let lang = self.lang;
        let t = copy(lang);
        let action_busy = state.action.is_some();
        let busy = action_busy || !matches!(state.phase, McpListPhase::Ready);
        let health_running = state.action == Some(McpAction::CheckingHealth(server.id.clone()));
        let tools_running = state.action == Some(McpAction::DiscoveringTools(server.id.clone()));
        let deleting = state.action == Some(McpAction::Deleting(server.id.clone()));
        let confirming = state.pending_delete.as_deref() == Some(server.id.as_str());
        let editor_open = state.editor.is_some();
        let status = state.statuses.get(&server.id);
        let discovered = state.tools.get(&server.id);

        let program_line = if server.args.is_empty() {
            server.program.clone()
        } else {
            format!("{} {}", server.program, server.args.join(" "))
        };
        let env_line = if server.env.is_empty() {
            t.env_empty.to_owned()
        } else {
            server.env.join(", ")
        };

        // 标题行：id + enabled + approvalPolicy + 真实阶段。
        let mut title_row = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_center()
            .gap(px(DSH_SPACE_6))
            .flex_1()
            .min_w_0()
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(server.id.clone()),
            )
            .child(
                Badge::new(
                    palette,
                    if server.enabled {
                        t.enabled
                    } else {
                        t.disabled
                    },
                )
                .tone(if server.enabled {
                    BadgeTone::Success
                } else {
                    BadgeTone::Quiet
                })
                .icon(if server.enabled {
                    IconKind::CircleCheck
                } else {
                    IconKind::CircleX
                }),
            )
            .child(
                Badge::new(palette, t.approval_value)
                    .tone(BadgeTone::Outline)
                    .icon(IconKind::Check),
            );
        match status {
            Some(status) => {
                let (tone, icon) = phase_tone(&status.phase);
                title_row = title_row.child(
                    Badge::new(palette, phase_label(t, &status.phase))
                        .tone(tone)
                        .icon(icon),
                );
            }
            None => {
                title_row = title_row.child(
                    Badge::new(palette, t.not_checked)
                        .tone(BadgeTone::Quiet)
                        .icon(IconKind::Clock),
                );
            }
        }

        let mut card = div()
            .id(format!("mcp-server-{}", server.id))
            .accessibility_id(format!("mcp-server-{}", server.id))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_start()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        div().flex_none().mt(px(2.0)).child(
                            Icon::new(IconKind::SquareTerminal)
                                .size(16.0)
                                .color(color(palette.label.secondary)),
                        ),
                    )
                    .child(title_row),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(format!("{}: {program_line}", t.program_label)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(format!("{}: {env_line}", t.env_label)),
            );

        if let Some(status) = status {
            if let Some(error) = status
                .error
                .as_deref()
                .filter(|error| !error.trim().is_empty())
            {
                card = card.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.warning)),
                        DSH_TYPE_SMALL,
                    )
                    .child(format!("{}: {error}", t.error_label)),
                );
            }
        }

        // 操作行：健康检查 / 发现工具 / 编辑 / 删除（二次确认）。
        let health_button = if health_running {
            Button::ghost(format!("mcp-health-{}", server.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(t.working)
                .disabled(true)
        } else {
            let id = server.id.clone();
            Button::outline(format!("mcp-health-{}", server.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Zap)
                .label(t.health)
                .disabled(busy)
                .accessibility_id(format!("mcp-health-{}", server.id))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.on_mcp_health_click(id.clone(), cx);
                }))
        };
        let tools_button = if tools_running {
            Button::ghost(format!("mcp-tools-{}", server.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(t.working)
                .disabled(true)
        } else {
            let id = server.id.clone();
            Button::outline(format!("mcp-tools-{}", server.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Wrench)
                .label(t.tools)
                .disabled(busy)
                .accessibility_id(format!("mcp-tools-{}", server.id))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.on_mcp_tools_click(id.clone(), cx);
                }))
        };
        let edit_id = server.id.clone();
        let edit_button = Button::outline(format!("mcp-edit-{}", server.id), palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Pen)
            .label(t.edit)
            .disabled(busy || editor_open)
            .accessibility_id(format!("mcp-edit-{}", server.id))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.on_mcp_edit_click(edit_id.clone(), cx);
            }));

        let mut actions = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(health_button)
            .child(tools_button)
            .child(edit_button);

        if confirming {
            let delete_id = server.id.clone();
            let cancel_id = server.id.clone();
            let confirm_button = if deleting {
                Button::ghost(format!("mcp-confirm-delete-{}", server.id), palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Spinner)
                    .label(t.working)
                    .disabled(true)
            } else {
                Button::danger(format!("mcp-confirm-delete-{}", server.id), palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Trash)
                    .label(t.confirm_delete)
                    .disabled(busy)
                    .accessibility_id(format!("mcp-confirm-delete-{}", server.id))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.on_mcp_delete_click(delete_id.clone(), cx);
                    }))
            };
            actions = actions.child(confirm_button).child(
                Button::outline(format!("mcp-cancel-delete-{}", server.id), palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .label(t.cancel)
                    .disabled(deleting)
                    .accessibility_id(format!("mcp-cancel-delete-{}", server.id))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.on_mcp_cancel_delete_click(cancel_id.clone(), cx);
                    })),
            );
        } else {
            let delete_id = server.id.clone();
            actions = actions.child(
                Button::outline(format!("mcp-delete-{}", server.id), palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Trash)
                    .label(t.delete)
                    .disabled(busy)
                    .accessibility_id(format!("mcp-delete-{}", server.id))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.on_mcp_delete_click(delete_id.clone(), cx);
                    })),
            );
        }

        card = card.child(actions);

        if confirming {
            card = card.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.warning)),
                    DSH_TYPE_SMALL,
                )
                .child(t.delete_prompt),
            );
        }

        if let Some(tools) = discovered {
            let mut panel = div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .pt(px(DSH_SPACE_6))
                .child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_6))
                        .w_full()
                        .min_w_0()
                        .child(
                            apply_type(
                                div().min_w_0().text_color(color(palette.label.primary)),
                                DSH_TYPE_SMALL_STRONG,
                            )
                            .child(t.tools_panel_title),
                        )
                        .child(
                            Badge::new(palette, tools.tools.len().to_string())
                                .tone(BadgeTone::Neutral)
                                .icon(IconKind::Wrench),
                        ),
                );
            if tools.tools.is_empty() {
                panel = panel.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(t.tools_empty),
                );
            } else {
                for tool in &tools.tools {
                    panel = panel.child(self.mcp_tool_card(tool, cx));
                }
            }
            panel = panel.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(t.tool_pref_note),
            );
            card = card.child(panel);
        }

        card.into_any_element()
    }

    fn mcp_tool_card(&self, tool: &McpTool, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let t = copy(self.lang);
        let mut badges = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_center()
            .gap(px(DSH_SPACE_6))
            .min_w_0();
        if tool.requires_approval {
            badges = badges.child(
                Badge::new(palette, t.tool_approval_required)
                    .tone(BadgeTone::Warning)
                    .icon(IconKind::TriangleAlert),
            );
        } else {
            badges = badges.child(
                Badge::new(palette, t.tool_approval_not_required)
                    .tone(BadgeTone::Quiet)
                    .icon(IconKind::CircleCheck),
            );
        }
        if tool.read_only {
            badges = badges.child(
                Badge::new(palette, t.tool_read_only)
                    .tone(BadgeTone::Info)
                    .icon(IconKind::Eye),
            );
        }
        if tool.destructive {
            badges = badges.child(
                Badge::new(palette, t.tool_destructive)
                    .tone(BadgeTone::Danger)
                    .icon(IconKind::TriangleAlert),
            );
        }
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_4))
            .p(px(DSH_SPACE_10))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_1))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_6))
                    .w_full()
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::Wrench)
                            .size(14.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(tool.name.clone()),
                    )
                    .child(badges),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(tool.capability.clone()),
            )
            .when(!tool.description.trim().is_empty(), |this| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(tool.description.clone()),
                )
            })
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(t.tools_schema),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p(px(DSH_SPACE_8))
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(schema_preview(tool)),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use chiron_client::TransportErrorKind;

    use super::*;
    use crate::dsh_theme::DSH_DARK;
    use crate::pages::plugins::{PluginsController, PluginsError, PluginsPhase, PluginsSource};
    use chiron_client::PluginsInfo;

    /// 最小 fake MCP source：各方法按脚本顺序返回结果，并记录调用。
    struct FakeMcpSource {
        lists: Mutex<VecDeque<Result<McpServerList, ClientError>>>,
        creates: Mutex<VecDeque<Result<McpServer, ClientError>>>,
        updates: Mutex<VecDeque<Result<McpServer, ClientError>>>,
        deletes: Mutex<VecDeque<Result<(), ClientError>>>,
        statuses: Mutex<VecDeque<Result<McpServerStatus, ClientError>>>,
        healths: Mutex<VecDeque<Result<McpServerStatus, ClientError>>>,
        tools: Mutex<VecDeque<Result<McpServerTools, ClientError>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeMcpSource {
        fn new() -> Self {
            Self {
                lists: Mutex::new(VecDeque::new()),
                creates: Mutex::new(VecDeque::new()),
                updates: Mutex::new(VecDeque::new()),
                deletes: Mutex::new(VecDeque::new()),
                statuses: Mutex::new(VecDeque::new()),
                healths: Mutex::new(VecDeque::new()),
                tools: Mutex::new(VecDeque::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, call: impl Into<String>) {
            self.calls.lock().expect("calls lock").push(call.into());
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls lock").clone()
        }

        fn push_list(&self, result: Result<McpServerList, ClientError>) {
            self.lists.lock().expect("lists lock").push_back(result);
        }

        fn push_create(&self, result: Result<McpServer, ClientError>) {
            self.creates.lock().expect("creates lock").push_back(result);
        }

        fn push_update(&self, result: Result<McpServer, ClientError>) {
            self.updates.lock().expect("updates lock").push_back(result);
        }

        fn push_delete(&self, result: Result<(), ClientError>) {
            self.deletes.lock().expect("deletes lock").push_back(result);
        }

        fn push_status(&self, result: Result<McpServerStatus, ClientError>) {
            self.statuses
                .lock()
                .expect("statuses lock")
                .push_back(result);
        }

        fn push_health(&self, result: Result<McpServerStatus, ClientError>) {
            self.healths.lock().expect("healths lock").push_back(result);
        }

        fn push_tools(&self, result: Result<McpServerTools, ClientError>) {
            self.tools.lock().expect("tools lock").push_back(result);
        }
    }

    fn no_result<T>() -> Result<T, ClientError> {
        Err(ClientError::Unsupported("no scripted result".to_owned()))
    }

    impl McpSource for FakeMcpSource {
        fn list_servers(&self) -> PluginsFuture<'_, Result<McpServerList, ClientError>> {
            Box::pin(async move {
                self.record("list");
                self.lists
                    .lock()
                    .expect("lists lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn create_server<'a>(
            &'a self,
            input: &'a McpServerInput,
        ) -> PluginsFuture<'a, Result<McpServer, ClientError>> {
            Box::pin(async move {
                self.record(format!("create:{}", input.id.clone().unwrap_or_default()));
                self.creates
                    .lock()
                    .expect("creates lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn update_server<'a>(
            &'a self,
            id: &'a str,
            input: &'a McpServerInput,
        ) -> PluginsFuture<'a, Result<McpServer, ClientError>> {
            Box::pin(async move {
                self.record(format!(
                    "update:{id}:{}",
                    input.id.clone().unwrap_or_default()
                ));
                self.updates
                    .lock()
                    .expect("updates lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn delete_server<'a>(&'a self, id: &'a str) -> PluginsFuture<'a, Result<(), ClientError>> {
            Box::pin(async move {
                self.record(format!("delete:{id}"));
                self.deletes
                    .lock()
                    .expect("deletes lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn server_status<'a>(
            &'a self,
            id: &'a str,
        ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>> {
            Box::pin(async move {
                self.record(format!("status:{id}"));
                self.statuses
                    .lock()
                    .expect("statuses lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn server_health<'a>(
            &'a self,
            id: &'a str,
        ) -> PluginsFuture<'a, Result<McpServerStatus, ClientError>> {
            Box::pin(async move {
                self.record(format!("health:{id}"));
                self.healths
                    .lock()
                    .expect("healths lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }

        fn server_tools<'a>(
            &'a self,
            id: &'a str,
        ) -> PluginsFuture<'a, Result<McpServerTools, ClientError>> {
            Box::pin(async move {
                self.record(format!("tools:{id}"));
                self.tools
                    .lock()
                    .expect("tools lock")
                    .pop_front()
                    .unwrap_or_else(no_result)
            })
        }
    }

    fn server(id: &str) -> McpServer {
        McpServer {
            id: id.to_owned(),
            program: "/usr/local/bin/mcp-server".to_owned(),
            args: vec!["--stdio".to_owned()],
            env: vec!["DOCS_TOKEN".to_owned()],
            enabled: true,
            enabled_tools: vec!["search".to_owned()],
            disabled_tools: vec!["write_page".to_owned()],
            approval_policy: McpApprovalPolicy::RequireForAll,
            request_timeout_ms: 30_000,
            call_timeout_ms: 60_000,
            shutdown_timeout_ms: 2_000,
            max_frame_bytes: 1_048_576,
            max_total_output_bytes: 8_388_608,
            max_in_flight: 4,
            max_tools_list_pages: 4,
            max_tools: 64,
            max_result_chars: 20_000,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_001,
        }
    }

    fn status(id: &str, phase: McpServerPhase, error: Option<&str>) -> McpServerStatus {
        McpServerStatus {
            id: id.to_owned(),
            phase,
            error: error.map(str::to_owned),
        }
    }

    fn tool() -> McpTool {
        McpTool {
            name: "search".to_owned(),
            capability: "mcp:docs/search".to_owned(),
            description: "Search the documentation".to_owned(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
            read_only: true,
            destructive: false,
            requires_approval: true,
        }
    }

    fn tools_view(id: &str, phase: McpServerPhase, tools: Vec<McpTool>) -> McpServerTools {
        McpServerTools {
            id: id.to_owned(),
            phase,
            error: None,
            tools,
        }
    }

    fn http_error(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("test error".to_owned()),
        }
    }

    /// 最小 fake 不含真实等待：同步轮询一次即可拿到结果（UI crate 不依赖 tokio）。
    fn block_on_ready<F: std::future::Future>(future: F) -> F::Output {
        use std::pin::pin;
        use std::task::{Context, Poll};

        let mut future = pin!(future);
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fake MCP source must resolve immediately"),
        }
    }

    fn refresh_with(
        controller: &mut McpController,
        source: &Arc<FakeMcpSource>,
    ) -> (u64, McpEffect) {
        let epoch = controller.begin_refresh().expect("refresh request");
        assert_eq!(controller.phase(), &McpListPhase::Loading);
        let result = block_on_ready(source.list_servers()).map_err(|e| McpUiError::from_client(&e));
        (epoch, controller.apply_list(epoch, result))
    }

    #[core::prelude::v1::test]
    fn list_loading_probes_real_statuses_and_surfaces_403_503_and_401() {
        let fake = Arc::new(FakeMcpSource::new());
        let mut controller = McpController::new(Some(fake.clone()));
        assert_eq!(controller.phase(), &McpListPhase::Loading);
        assert!(
            !controller.can_manage(),
            "nothing is editable before a real list loads"
        );

        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs")],
        }));
        let (_, effect) = refresh_with(&mut controller, &fake);
        assert_eq!(controller.phase(), &McpListPhase::Ready);
        assert_eq!(controller.servers().len(), 1);
        assert_eq!(effect.probe, vec!["docs".to_owned()]);
        assert!(effect.event.is_none() && !effect.reload);
        assert!(controller.can_manage());
        // 列表加载只显示 enabled/approvalPolicy 与“未检查”，阶段来自真实 status 快照。
        assert!(controller.status("docs").is_none());

        let epoch = controller.begin_status_probe("docs").expect("status probe");
        fake.push_status(Ok(status("docs", McpServerPhase::Idle, None)));
        let probe_result =
            block_on_ready(fake.server_status("docs")).map_err(|e| McpUiError::from_client(&e));
        assert_eq!(
            controller.apply_status_probe(epoch, "docs", probe_result),
            None
        );
        assert_eq!(
            controller.status("docs").expect("status stored").phase,
            McpServerPhase::Idle
        );
        // 同一个 server 不会重复探测直到前一次结束。
        assert!(controller.begin_status_probe("docs").is_some());
        assert!(controller.begin_status_probe("docs").is_none());

        // 非管理员：真实 403 → Failed(Forbidden)，列表为空且不可编辑。
        fake.push_list(Err(http_error(403, "forbidden")));
        let (_, effect) = refresh_with(&mut controller, &fake);
        assert!(effect.event.is_none());
        assert_eq!(
            controller.phase(),
            &McpListPhase::Failed(McpUiError::Forbidden)
        );
        assert!(
            controller.servers().is_empty(),
            "403 never leaves an editable list"
        );
        assert_eq!(controller.action_error(), Some(McpUiError::Forbidden));
        assert!(!controller.open_create());
        assert!(!controller.open_edit("docs"));

        // 503：网关没有 MCP 存储。
        fake.push_list(Err(http_error(503, "mcp_store_unavailable")));
        refresh_with(&mut controller, &fake);
        assert_eq!(
            controller.phase(),
            &McpListPhase::Failed(McpUiError::ServiceUnavailable)
        );

        // 401：清空并事件通知宿主。
        fake.push_list(Err(ClientError::Unauthenticated("expired".to_owned())));
        let (_, effect) = refresh_with(&mut controller, &fake);
        assert_eq!(effect.event, Some(PluginsEvent::Unauthenticated));
        assert_eq!(controller.phase(), &McpListPhase::Unauthenticated);
        assert!(controller.servers().is_empty());

        // 没有 source：真实的 Unsupported，不发请求。
        let mut none = McpController::new(None);
        assert_eq!(none.phase(), &McpListPhase::Failed(McpUiError::Unsupported));
        assert!(none.begin_refresh().is_none());
        assert!(!none.open_create());
    }

    #[core::prelude::v1::test]
    fn create_edit_save_failure_and_reload_flows() {
        let fake = Arc::new(FakeMcpSource::new());
        let mut controller = McpController::new(Some(fake.clone()));
        fake.push_list(Ok(McpServerList { servers: vec![] }));
        refresh_with(&mut controller, &fake);

        // 创建：打开表单 → 构建请求 → 保存成功 → 关闭表单并重新拉列表。
        assert!(controller.open_create());
        let editor = controller.editor().cloned().expect("editor");
        assert!(editor.id.is_none());
        assert!(!controller.open_create(), "only one editor at a time");
        let epoch = controller.begin_save().expect("save started");
        assert_eq!(controller.action(), Some(&McpAction::Saving));
        assert!(controller.begin_save().is_none(), "no concurrent saves");

        fake.push_create(Ok(server("docs")));
        let result: Result<McpServer, ClientError> = block_on_ready(
            fake.create_server(
                &build_mcp_server_input(&McpFormValues {
                    id: "docs".to_owned(),
                    program: "/usr/local/bin/mcp-server".to_owned(),
                    enabled: true,
                    ..McpFormValues::default()
                })
                .expect("valid input"),
            ),
        );
        let effect = controller.apply_save(epoch, result.map_err(|e| McpUiError::from_client(&e)));
        assert!(effect.reload, "save success reloads the authoritative list");
        assert_eq!(controller.editor(), None);
        assert_eq!(controller.action(), None);
        assert_eq!(controller.servers().len(), 1);
        assert_eq!(controller.action_error(), None);

        // 列表重新拉取后，编辑已有 server。
        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs")],
        }));
        refresh_with(&mut controller, &fake);
        assert!(!controller.open_edit("missing"));
        assert!(controller.open_edit("docs"));
        let epoch = controller.begin_save().expect("update started");
        let mut updated = server("docs");
        updated.max_tools = 32;
        controller.set_form_problem(Some(McpFormProblem::Number));
        let effect = controller.apply_save(epoch, Ok(updated.clone()));
        assert!(effect.reload);
        assert_eq!(controller.form_problem(), None);
        assert_eq!(controller.server("docs").expect("updated").max_tools, 32);

        // 保存失败：表单与已确认列表都保留，只记录错误，不触发 reload。
        assert!(controller.open_edit("docs"));
        let epoch = controller.begin_save().expect("update started");
        let effect = controller.apply_save(epoch, Err(McpUiError::BadRequest));
        assert!(!effect.reload);
        assert!(
            controller.editor().is_some(),
            "failed save keeps the form open"
        );
        assert_eq!(controller.action(), None);
        assert_eq!(controller.action_error(), Some(McpUiError::BadRequest));
        assert_eq!(
            controller.server("docs").expect("still listed").max_tools,
            32
        );

        // 过期的代数结果被丢弃，不影响当前动作。
        let epoch = controller.begin_save().expect("update started");
        let stale = controller.apply_save(epoch.wrapping_sub(1), Ok(server("ghost")));
        assert_eq!(stale, McpEffect::default());
        assert_eq!(controller.action(), Some(&McpAction::Saving));
        assert!(controller.server("ghost").is_none());

        // 401：清空并通知宿主。
        let effect = controller.apply_save(epoch, Err(McpUiError::Unauthenticated));
        assert_eq!(effect.event, Some(PluginsEvent::Unauthenticated));
        assert_eq!(controller.phase(), &McpListPhase::Unauthenticated);
        assert!(controller.servers().is_empty());
        assert!(controller.editor().is_none());

        assert_eq!(
            fake.calls(),
            vec![
                "list".to_owned(),
                "create:docs".to_owned(),
                "list".to_owned()
            ]
        );
    }

    #[core::prelude::v1::test]
    fn delete_needs_a_second_click_and_reloads_on_success() {
        let fake = Arc::new(FakeMcpSource::new());
        let mut controller = McpController::new(Some(fake.clone()));
        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs"), server("zeta")],
        }));
        refresh_with(&mut controller, &fake);

        // 第一次点击只进入待确认，不发请求。
        assert!(controller.begin_delete("docs").is_none());
        assert!(controller.request_delete("docs"));
        assert_eq!(controller.pending_delete(), Some("docs"));
        assert!(
            controller.begin_delete("zeta").is_none(),
            "wrong id cannot be confirmed"
        );
        controller.cancel_delete();
        assert!(controller.begin_delete("docs").is_none());
        assert!(!controller.request_delete("missing"));

        // 再次点击同一 id 才真正删除。
        assert!(controller.request_delete("docs"));
        let epoch = controller.begin_delete("docs").expect("delete started");
        assert_eq!(
            controller.action(),
            Some(&McpAction::Deleting("docs".to_owned()))
        );
        fake.push_delete(Ok(()));
        let result =
            block_on_ready(fake.delete_server("docs")).map_err(|e| McpUiError::from_client(&e));
        let effect = controller.apply_delete(epoch, result);
        assert!(effect.reload);
        assert_eq!(
            controller
                .servers()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["zeta"]
        );
        assert_eq!(controller.pending_delete(), None);
        assert_eq!(controller.action_error(), None);

        // 删除失败：保留列表，清除待确认，记录真实错误。
        assert!(controller.request_delete("zeta"));
        let epoch = controller.begin_delete("zeta").expect("delete started");
        let effect = controller.apply_delete(epoch, Err(McpUiError::NotFound));
        assert!(!effect.reload);
        assert_eq!(controller.servers().len(), 1);
        assert_eq!(controller.pending_delete(), None);
        assert_eq!(controller.action_error(), Some(McpUiError::NotFound));

        // 401 删除清空。
        assert!(controller.request_delete("zeta"));
        let epoch = controller.begin_delete("zeta").expect("delete started");
        let effect = controller.apply_delete(epoch, Err(McpUiError::Unauthenticated));
        assert_eq!(effect.event, Some(PluginsEvent::Unauthenticated));
        assert!(controller.servers().is_empty());
        assert_eq!(
            fake.calls(),
            vec!["list".to_owned(), "delete:docs".to_owned()]
        );
    }

    #[core::prelude::v1::test]
    fn health_check_and_tool_discovery_show_real_results_and_failures() {
        let fake = Arc::new(FakeMcpSource::new());
        let mut controller = McpController::new(Some(fake.clone()));
        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs")],
        }));
        refresh_with(&mut controller, &fake);

        // 健康检查：HTTP 200 但 phase=unavailable 是真实失败状态，不是动作错误。
        let epoch = controller.begin_health("docs").expect("health started");
        assert_eq!(
            controller.action(),
            Some(&McpAction::CheckingHealth("docs".to_owned()))
        );
        fake.push_health(Ok(status(
            "docs",
            McpServerPhase::Unavailable,
            Some("spawn failed: program not found"),
        )));
        let result =
            block_on_ready(fake.server_health("docs")).map_err(|e| McpUiError::from_client(&e));
        let effect = controller.apply_health(epoch, result);
        assert_eq!(effect, McpEffect::default());
        assert_eq!(controller.action(), None);
        let observed = controller.status("docs").expect("availability stored");
        assert_eq!(observed.phase, McpServerPhase::Unavailable);
        assert_eq!(
            observed.error.as_deref(),
            Some("spawn failed: program not found")
        );
        assert_eq!(
            controller.action_error(),
            None,
            "server failure is not a transport error"
        );

        // 工具发现成功：工具清单、schema、审批要求与 phase 一起落地。
        let epoch = controller.begin_tools("docs").expect("tools started");
        assert_eq!(
            controller.action(),
            Some(&McpAction::DiscoveringTools("docs".to_owned()))
        );
        let discovered = tools_view("docs", McpServerPhase::Running, vec![tool()]);
        let effect = controller.apply_tools(epoch, Ok(discovered.clone()));
        assert_eq!(effect, McpEffect::default());
        let stored = controller.tools("docs").expect("tools stored");
        assert_eq!(stored.tools.len(), 1);
        assert_eq!(stored.tools[0].capability, "mcp:docs/search");
        assert_eq!(
            stored.tools[0].input_schema["required"],
            serde_json::json!(["query"])
        );
        assert!(stored.tools[0].requires_approval);
        assert_eq!(
            controller.status("docs").expect("phase updated").phase,
            McpServerPhase::Running
        );
        assert!(controller.action_error().is_none());

        // 响应 id 与请求不一致：拒绝并保留已有结果。
        let epoch = controller.begin_tools("docs").expect("tools started");
        let wrong = tools_view("zeta", McpServerPhase::Running, vec![]);
        let _ = controller.apply_tools(epoch, Ok(wrong));
        assert_eq!(controller.action_error(), Some(McpUiError::InvalidResponse));
        assert_eq!(controller.tools("docs").expect("kept").tools.len(), 1);

        // 健康检查网关错误：记录 HTTP 类别，保留之前观测到的真实状态。
        let epoch = controller.begin_health("docs").expect("health started");
        let _ = controller.apply_health(epoch, Err(McpUiError::ServiceUnavailable));
        assert_eq!(
            controller.action_error(),
            Some(McpUiError::ServiceUnavailable)
        );
        assert_eq!(
            controller.status("docs").expect("kept").phase,
            McpServerPhase::Running
        );

        // 不存在的 server 不能触发真实请求。
        assert!(controller.begin_health("missing").is_none());
        assert!(controller.begin_tools("missing").is_none());
    }

    #[core::prelude::v1::test]
    fn stale_probe_results_are_discarded_after_health_or_refresh() {
        let fake = Arc::new(FakeMcpSource::new());
        let mut controller = McpController::new(Some(fake.clone()));
        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs")],
        }));
        let (_, effect) = refresh_with(&mut controller, &fake);
        assert_eq!(effect.probe, vec!["docs".to_owned()]);

        // 手动健康检查接管在途快照探测；迟到的 status 结果被丢弃。
        let probe_epoch = controller.begin_status_probe("docs").expect("probe");
        let health_epoch = controller.begin_health("docs").expect("health");
        let late: Result<McpServerStatus, McpUiError> =
            Ok(status("docs", McpServerPhase::Idle, None));
        assert_eq!(
            controller.apply_status_probe(probe_epoch, "docs", late),
            None
        );
        assert!(
            controller.status("docs").is_none(),
            "stale probe must not overwrite"
        );
        let _ = controller.apply_health(
            health_epoch,
            Ok(status("docs", McpServerPhase::Running, None)),
        );
        assert_eq!(
            controller.status("docs").expect("health result").phase,
            McpServerPhase::Running
        );

        // 刷新后旧代数的探测结果也被丢弃。
        fake.push_list(Ok(McpServerList {
            servers: vec![server("docs")],
        }));
        let (probe_epoch, _) = refresh_with(&mut controller, &fake);
        fake.push_list(Ok(McpServerList { servers: vec![] }));
        refresh_with(&mut controller, &fake);
        let stale = Ok(status("docs", McpServerPhase::Running, None));
        assert_eq!(
            controller.apply_status_probe(probe_epoch, "docs", stale),
            None
        );
        assert!(controller.servers().is_empty());
        assert!(controller.status("docs").is_none());
    }

    #[core::prelude::v1::test]
    fn form_builder_normalizes_fields_and_rejects_invalid_input() {
        let values = McpFormValues {
            id: "  docs  ".to_owned(),
            program: "  /usr/local/bin/mcp-server  ".to_owned(),
            args: "--stdio\n\n--root\n /srv/docs \n".to_owned(),
            env_refs: "DOCS_TOKEN, DOCS_HOME\nDOCS_TOKEN".to_owned(),
            enabled_tools: "search\nread_page, search".to_owned(),
            disabled_tools: "write_page".to_owned(),
            enabled: false,
            request_timeout_ms: " 30000 ".to_owned(),
            call_timeout_ms: "60000".to_owned(),
            shutdown_timeout_ms: String::new(),
            max_frame_bytes: "1048576".to_owned(),
            max_total_output_bytes: "8388608".to_owned(),
            max_in_flight: "4".to_owned(),
            max_tools_list_pages: "4".to_owned(),
            max_tools: "64".to_owned(),
            max_result_chars: "20000".to_owned(),
        };
        let input = build_mcp_server_input(&values).expect("valid form");
        assert_eq!(input.id.as_deref(), Some("docs"));
        assert_eq!(input.program, "/usr/local/bin/mcp-server");
        assert_eq!(input.args, vec!["--stdio", "--root", "/srv/docs"]);
        assert_eq!(input.env, vec!["DOCS_TOKEN", "DOCS_HOME"]);
        assert_eq!(input.enabled_tools, vec!["search", "read_page"]);
        assert_eq!(input.disabled_tools, vec!["write_page"]);
        assert!(!input.enabled);
        assert_eq!(
            input.approval_policy,
            Some(McpApprovalPolicy::RequireForAll)
        );
        assert_eq!(input.request_timeout_ms, Some(30_000));
        assert_eq!(input.call_timeout_ms, Some(60_000));
        assert_eq!(
            input.shutdown_timeout_ms, None,
            "blank keeps the gateway default"
        );
        assert_eq!(input.max_tools, Some(64));
        // 请求体只携带规范化后的 camelCase 字段；审批策略永远是 require_for_all。
        let body = serde_json::to_value(&input).expect("serialize input");
        assert_eq!(body["id"], serde_json::json!("docs"));
        assert_eq!(body["approvalPolicy"], serde_json::json!("require_for_all"));
        assert_eq!(body["env"], serde_json::json!(["DOCS_TOKEN", "DOCS_HOME"]));
        assert!(body.get("shutdownTimeoutMs").is_none());
        assert!(body.get("envValues").is_none());

        // 从 server 视图还原再构建：所有字段保持一致（编辑是完整替换）。
        let restored = build_mcp_server_input(&McpFormValues::from_server(&server("docs")))
            .expect("server form is valid");
        assert_eq!(restored.program, server("docs").program);
        assert_eq!(restored.args, server("docs").args);
        assert_eq!(restored.env, server("docs").env);
        assert_eq!(restored.enabled_tools, server("docs").enabled_tools);
        assert_eq!(restored.disabled_tools, server("docs").disabled_tools);
        assert_eq!(restored.request_timeout_ms, Some(30_000));
        assert_eq!(restored.max_result_chars, Some(20_000));
        assert_eq!(
            restored.approval_policy,
            Some(McpApprovalPolicy::RequireForAll)
        );

        // 非法表单在本地给出稳定问题码，不触发任何网络请求。
        let base = values.clone();
        let cases: Vec<(McpFormValues, McpFormProblem)> = vec![
            (
                McpFormValues {
                    id: "Docs".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ServerId,
            ),
            (
                McpFormValues {
                    id: "-docs".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ServerId,
            ),
            (
                McpFormValues {
                    id: String::new(),
                    ..base.clone()
                },
                McpFormProblem::ServerId,
            ),
            (
                McpFormValues {
                    program: String::new(),
                    ..base.clone()
                },
                McpFormProblem::ProgramEmpty,
            ),
            (
                McpFormValues {
                    program: "mcp-server".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ProgramNotAbsolute,
            ),
            (
                McpFormValues {
                    program: "C:\\Tools\\run.ps1".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ProgramScript,
            ),
            (
                McpFormValues {
                    program: "/opt/run.sh".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ProgramScript,
            ),
            (
                McpFormValues {
                    program: format!("/{}", "a".repeat(4096)),
                    ..base.clone()
                },
                McpFormProblem::ProgramTooLong,
            ),
            (
                McpFormValues {
                    env_refs: "DOCS_TOKEN=sk-value".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::EnvNotName,
            ),
            (
                McpFormValues {
                    enabled_tools: "bad/tool".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::ToolName,
            ),
            (
                McpFormValues {
                    max_in_flight: "0".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::Number,
            ),
            (
                McpFormValues {
                    max_tools: "-1".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::Number,
            ),
            (
                McpFormValues {
                    call_timeout_ms: "1.5".to_owned(),
                    ..base.clone()
                },
                McpFormProblem::Number,
            ),
        ];
        for (values, expected) in cases {
            assert_eq!(
                build_mcp_server_input(&values),
                Err(expected),
                "unexpected build result for {values:?}"
            );
        }
        // Windows 绝对路径与 UNC 路径都是合法的 program。
        for program in [
            "C:\\Tools\\mcp-server.exe",
            "\\\\server\\share\\mcp.exe",
            "/opt/mcp",
        ] {
            let ok = build_mcp_server_input(&McpFormValues {
                program: program.to_owned(),
                ..base.clone()
            });
            assert!(
                ok.is_ok(),
                "{program} must be accepted as an absolute program"
            );
        }
    }

    #[core::prelude::v1::test]
    fn error_mapping_and_local_copy_cover_all_three_languages() {
        assert_eq!(
            McpUiError::from_client(&ClientError::Unauthenticated("expired".to_owned())),
            McpUiError::Unauthenticated
        );
        assert_eq!(
            McpUiError::from_client(&http_error(400, "invalid_mcp_server")),
            McpUiError::BadRequest
        );
        assert_eq!(
            McpUiError::from_client(&http_error(403, "forbidden")),
            McpUiError::Forbidden
        );
        assert_eq!(
            McpUiError::from_client(&http_error(404, "not_found")),
            McpUiError::NotFound
        );
        assert_eq!(
            McpUiError::from_client(&http_error(409, "mcp_server_conflict")),
            McpUiError::Conflict
        );
        assert_eq!(
            McpUiError::from_client(&http_error(503, "mcp_store_unavailable")),
            McpUiError::ServiceUnavailable
        );
        assert_eq!(
            McpUiError::from_client(&http_error(500, "internal_error")),
            McpUiError::Unavailable
        );
        assert_eq!(
            McpUiError::from_client(&http_error(405, "method_not_allowed")),
            McpUiError::Unknown
        );
        assert_eq!(
            McpUiError::from_client(&ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                message: "timed out".to_owned(),
            }),
            McpUiError::Unavailable
        );
        assert_eq!(
            McpUiError::from_client(&ClientError::InvalidResponse("bad".to_owned())),
            McpUiError::InvalidResponse
        );
        assert_eq!(
            McpUiError::from_client(&ClientError::Unsupported("no".to_owned())),
            McpUiError::Unsupported
        );
        assert_eq!(
            McpUiError::from_client(&ClientError::Config("bad".to_owned())),
            McpUiError::Unknown
        );
        assert!(McpUiError::Unauthenticated.is_unauthenticated());
        assert!(!McpUiError::Forbidden.is_unauthenticated());

        let errors = [
            McpUiError::Unauthenticated,
            McpUiError::BadRequest,
            McpUiError::Forbidden,
            McpUiError::NotFound,
            McpUiError::Conflict,
            McpUiError::ServiceUnavailable,
            McpUiError::Unavailable,
            McpUiError::InvalidResponse,
            McpUiError::Unsupported,
            McpUiError::Unknown,
        ];
        let problems = [
            McpFormProblem::ServerId,
            McpFormProblem::ProgramEmpty,
            McpFormProblem::ProgramNotAbsolute,
            McpFormProblem::ProgramTooLong,
            McpFormProblem::ProgramScript,
            McpFormProblem::EnvNotName,
            McpFormProblem::ToolName,
            McpFormProblem::Number,
        ];
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            let t = copy(lang);
            for error in errors {
                let text = error_text(t, error);
                assert!(!text.trim().is_empty(), "{lang:?} {error:?} is empty");
                let _ = error_icon(error);
            }
            for problem in problems {
                assert!(!problem_text(t, problem).trim().is_empty());
            }
            assert!(!t.title.trim().is_empty());
            assert!(!t.subtitle.trim().is_empty());
            assert!(t.approval_note.contains("require_for_all"));
            assert!(t.err_forbidden.contains("403"));
            assert!(t.err_bad_request.contains("400"));
            assert!(t.err_not_found.contains("404"));
            assert!(t.err_conflict.contains("409"));
            assert!(t.err_service_unavailable.contains("503"));
            assert!(t.approval_value == "require_for_all");
            // 每种语言展示的已知阶段都必须非空。
            for phase in [
                McpServerPhase::Disabled,
                McpServerPhase::Idle,
                McpServerPhase::Running,
                McpServerPhase::Unavailable,
                McpServerPhase::Stopped,
                McpServerPhase::Shutdown,
                McpServerPhase::Unknown("starting".to_owned()),
            ] {
                assert!(!phase_label(t, &phase).trim().is_empty());
                let _ = phase_tone(&phase);
            }
        }
        assert_eq!(copy(Lang::ZhCn).title, "MCP 服务器");
        assert_eq!(copy(Lang::EnUs).title, "MCP servers");
        assert!(copy(Lang::EnUs).err_forbidden.contains("admin:write"));
        assert!(copy(Lang::ZhCn).err_forbidden.contains("403"));
        assert!(copy(Lang::Ar).title.contains("MCP"));
        assert!(
            phase_label(
                copy(Lang::EnUs),
                &McpServerPhase::Unknown("starting".to_owned())
            )
            .contains("starting"),
            "unknown phases show the gateway's real value"
        );
        assert!(matches!(
            error_icon(McpUiError::Forbidden),
            IconKind::CircleX
        ));
    }

    #[core::prelude::v1::test]
    fn page_without_client_is_unsupported_and_with_sources_starts_loading() {
        let palette = DSH_DARK.palette;
        let page = PluginsPage::new(None, palette, Lang::ZhCn);
        assert_eq!(
            page.state().phase,
            PluginsPhase::Failed(PluginsError::Unsupported)
        );
        assert_eq!(
            page.mcp_state().phase,
            McpListPhase::Failed(McpUiError::Unsupported)
        );
        assert!(page.mcp_state().servers.is_empty());
        assert!(page.mcp_controller().source().is_none());

        // 仅注入主清单 source：MCP 区仍显示真实的 Unsupported，不伪造可管理。
        let page = PluginsPage::with_source(Arc::new(StubPluginsSource), palette, Lang::EnUs);
        assert_eq!(page.state().phase, PluginsPhase::Loading);
        assert_eq!(
            page.mcp_state().phase,
            McpListPhase::Failed(McpUiError::Unsupported)
        );

        // 同时注入两个 source：两边都从真实的 Loading 开始。
        let mcp_source: Arc<dyn McpSource> = Arc::new(FakeMcpSource::new());
        let page =
            PluginsPage::with_sources(Arc::new(StubPluginsSource), mcp_source, palette, Lang::Ar);
        assert_eq!(page.state().phase, PluginsPhase::Loading);
        assert_eq!(page.mcp_state().phase, McpListPhase::Loading);
        assert!(page.mcp_controller().source().is_some());
        assert_eq!(page.lang(), Lang::Ar);
    }

    /// 主清单的最小 stub source：本测试只检查页面的初始状态，不触发异步请求。
    struct StubPluginsSource;

    impl PluginsSource for StubPluginsSource {
        fn get_plugins(&self) -> PluginsFuture<'_, Result<PluginsInfo, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("stub".to_owned())) })
        }

        fn set_plugin_tool_enabled<'a>(
            &'a self,
            _name: &'a str,
            _enabled: bool,
        ) -> PluginsFuture<'a, Result<PluginsInfo, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("stub".to_owned())) })
        }
    }

    #[core::prelude::v1::test]
    fn existing_plugin_toggle_accepts_mcp_and_use_mcp_preference_names() {
        use chiron_client::{ModelProviderInfo, RuntimeCapabilities, RuntimeToolInfo};

        let info = PluginsInfo {
            agent_configured: true,
            tools: vec![
                RuntimeToolInfo {
                    name: "use_mcp".to_owned(),
                    description: "MCP proxy".to_owned(),
                    enabled: true,
                },
                RuntimeToolInfo {
                    name: "mcp:docs/search".to_owned(),
                    description: "Search docs".to_owned(),
                    enabled: true,
                },
            ],
            provider: Some(ModelProviderInfo {
                provider_type: "openai_compatible".to_owned(),
                protocol: "openai_chat_completions".to_owned(),
                model: Some("m".to_owned()),
                credentials_configured: true,
                endpoint_origin: Some("http://127.0.0.1:9".to_owned()),
                probe_supported: true,
            }),
            reason: None,
            capabilities: RuntimeCapabilities {
                tool_preferences: true,
                ..RuntimeCapabilities::default()
            },
        };

        let fake = Arc::new(RecordingPluginsSource::new(info));
        let mut controller = PluginsController::new(Some(fake.clone()));
        let epoch = controller.begin_refresh().expect("refresh");
        let loaded =
            block_on_ready(fake.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_load(epoch, loaded), None);

        // 偏好键 `mcp:docs/search` 是真实注册的工具名，可以启停；参数被原样传给 source。
        let epoch = controller
            .begin_toggle("mcp:docs/search")
            .expect("toggle mcp tool");
        let loaded = block_on_ready(fake.set_plugin_tool_enabled("mcp:docs/search", false))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_toggle(epoch, loaded), None);
        assert!(!controller.info().expect("info").tools[1].enabled);
        assert!(controller.info().expect("info").tools[0].enabled);

        let epoch = controller.begin_toggle("use_mcp").expect("toggle use_mcp");
        let loaded = block_on_ready(fake.set_plugin_tool_enabled("use_mcp", false))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_toggle(epoch, loaded), None);
        assert!(!controller.info().expect("info").tools[0].enabled);
        assert!(!controller.info().expect("info").tools[1].enabled);

        assert_eq!(
            fake.toggle_calls(),
            vec![
                ("mcp:docs/search".to_owned(), false),
                ("use_mcp".to_owned(), false),
            ]
        );
        // 未注册的偏好名仍被拒绝。
        assert!(controller.begin_toggle("mcp:docs/missing").is_none());
    }

    /// 记录启停调用的最小 fake（只覆盖已注册工具的启停）。
    struct RecordingPluginsSource {
        info: Mutex<PluginsInfo>,
        calls: Mutex<Vec<(String, bool)>>,
    }

    impl RecordingPluginsSource {
        fn new(info: PluginsInfo) -> Self {
            Self {
                info: Mutex::new(info),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn toggle_calls(&self) -> Vec<(String, bool)> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl PluginsSource for RecordingPluginsSource {
        fn get_plugins(&self) -> PluginsFuture<'_, Result<PluginsInfo, ClientError>> {
            let info = self.info.lock().expect("info lock").clone();
            Box::pin(async move { Ok(info) })
        }

        fn set_plugin_tool_enabled<'a>(
            &'a self,
            name: &'a str,
            enabled: bool,
        ) -> PluginsFuture<'a, Result<PluginsInfo, ClientError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .expect("calls lock")
                    .push((name.to_owned(), enabled));
                let mut info = self.info.lock().expect("info lock");
                if let Some(tool) = info.tools.iter_mut().find(|tool| tool.name == name) {
                    tool.enabled = enabled;
                }
                Ok(info.clone())
            })
        }
    }
}
