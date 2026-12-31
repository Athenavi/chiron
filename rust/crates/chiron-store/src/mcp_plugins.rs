//! 按租户隔离的 MCP server 配置仓储（schema v19）。
//!
//! - 没有记录表示“没有配置任何 MCP server”：迁移与本模块都不会预置 server，也不会因此
//!   启动任何子进程。
//! - 所有读写 SQL 都带 `tenant_id`；不同租户的 server 互不可见、互不覆盖。
//! - `program` 必须是绝对路径（不含 NUL）；脚本扩展名由网关再做一层拒绝。`args`、
//!   `enabled_tools`、`disabled_tools` 是结构化字符串数组；`env` 只保存**环境变量名**引用，
//!   值永远不落库、不进入审计。
//! - 每次成功的创建 / 更新 / 删除都在同一 IMMEDIATE 事务内写一条 `audit_events` 审计事件，
//!   详情只有计数/开关/策略等元数据，不含参数原文或环境变量值。
//! - 每个租户最多 [`MCP_SERVERS_MAX_PER_TENANT`] 个 server；重复 id 返回
//!   [`StoreError::Conflict`]，更新/删除不存在的 id 返回 [`StoreError::NotFound`]。

use std::path::Path;

use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::{AUDIT_DETAILS_MAX_BYTES, sanitize_audit_details};
use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, now_ms};

/// 每个租户允许配置的 MCP server 上限。
pub const MCP_SERVERS_MAX_PER_TENANT: usize = 64;
/// server id 最大字符数（与引擎的白名单一致）。
pub const MCP_SERVER_ID_MAX_CHARS: usize = 32;
/// 可执行文件路径最大字符数。
pub const MCP_PROGRAM_MAX_CHARS: usize = 4096;
/// argv 最多条目数。
pub const MCP_ARGS_MAX_COUNT: usize = 64;
/// 单个 argv 最大字符数。
pub const MCP_ARG_MAX_CHARS: usize = 4096;
/// argv JSON 序列化后的字节上限。
pub const MCP_ARGS_MAX_BYTES: usize = 16 * 1024;
/// 环境变量引用名最多条目数。
pub const MCP_ENV_MAX_COUNT: usize = 32;
/// 环境变量名最大字符数。
pub const MCP_ENV_NAME_MAX_CHARS: usize = 128;
/// enabled/disabled 工具列表各自的条目上限。
pub const MCP_TOOLS_MAX_COUNT: usize = 128;
/// MCP 工具名最大字符数。
pub const MCP_TOOL_NAME_MAX_CHARS: usize = 128;
/// 工具列表 JSON 序列化后的字节上限。
pub const MCP_TOOLS_MAX_BYTES: usize = 16 * 1024;
/// `requestTimeoutMs` 最小值。
pub const MCP_REQUEST_TIMEOUT_MS_MIN: u64 = 1;
/// `requestTimeoutMs` 最大值。
pub const MCP_REQUEST_TIMEOUT_MS_MAX: u64 = 600_000;
/// `callTimeoutMs` 最小值。
pub const MCP_CALL_TIMEOUT_MS_MIN: u64 = 1;
/// `callTimeoutMs` 最大值。
pub const MCP_CALL_TIMEOUT_MS_MAX: u64 = 36_000_000;
/// `shutdownTimeoutMs` 最小值。
pub const MCP_SHUTDOWN_TIMEOUT_MS_MIN: u64 = 1;
/// `shutdownTimeoutMs` 最大值。
pub const MCP_SHUTDOWN_TIMEOUT_MS_MAX: u64 = 60_000;
/// `maxFrameBytes` 最小值。
pub const MCP_MAX_FRAME_BYTES_MIN: u64 = 1024;
/// `maxFrameBytes` 最大值。
pub const MCP_MAX_FRAME_BYTES_MAX: u64 = 64 * 1024 * 1024;
/// `maxTotalOutputBytes` 最小值。
pub const MCP_MAX_TOTAL_OUTPUT_BYTES_MIN: u64 = 4096;
/// `maxTotalOutputBytes` 最大值。
pub const MCP_MAX_TOTAL_OUTPUT_BYTES_MAX: u64 = 1024 * 1024 * 1024;
/// `maxInFlight` 最小值。
pub const MCP_MAX_IN_FLIGHT_MIN: u64 = 1;
/// `maxInFlight` 最大值。
pub const MCP_MAX_IN_FLIGHT_MAX: u64 = 64;
/// `maxToolsListPages` 最小值。
pub const MCP_MAX_TOOLS_LIST_PAGES_MIN: u64 = 1;
/// `maxToolsListPages` 最大值。
pub const MCP_MAX_TOOLS_LIST_PAGES_MAX: u64 = 100;
/// `maxTools` 最小值。
pub const MCP_MAX_TOOLS_MIN: u64 = 1;
/// `maxTools` 最大值。
pub const MCP_MAX_TOOLS_MAX: u64 = 2048;
/// `maxResultChars` 最小值。
pub const MCP_MAX_RESULT_CHARS_MIN: u64 = 1;
/// `maxResultChars` 最大值（与引擎 `MAX_RESULT_CHARS` 一致）。
pub const MCP_MAX_RESULT_CHARS_MAX: u64 = 1024 * 1024;

/// 审批策略：所有调用都需要审批（默认）。
pub const MCP_APPROVAL_REQUIRE_FOR_ALL: &str = "require_for_all";
/// 旧的审批策略值：只为兼容历史配置/数据库行而接受；引擎不再依据服务端注解豁免审批，
/// 网关写入时会归一化为 [`MCP_APPROVAL_REQUIRE_FOR_ALL`]，历史行也按 `require_for_all` 执行。
pub const MCP_APPROVAL_ALLOW_ANNOTATED_READ_ONLY: &str = "allow_annotated_read_only";

/// 审计动作：创建 MCP server 配置。
pub const AUDIT_ACTION_MCP_SERVER_CREATED: &str = "admin.mcp_server.created";
/// 审计动作：更新 MCP server 配置。
pub const AUDIT_ACTION_MCP_SERVER_UPDATED: &str = "admin.mcp_server.updated";
/// 审计动作：删除 MCP server 配置。
pub const AUDIT_ACTION_MCP_SERVER_DELETED: &str = "admin.mcp_server.deleted";
/// 审计目标类型：MCP server 配置。
pub const AUDIT_TARGET_MCP_SERVER: &str = "mcp_server";

/// 创建 / 全量更新一个 MCP server 的配置入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerInput {
    /// 显式 server id（`[a-z0-9][a-z0-9_-]{0..31}`）。
    pub id: String,
    /// MCP server 可执行文件的绝对路径。
    pub program: String,
    /// argv（逐项传递，不经过 shell）。
    pub args: Vec<String>,
    /// 环境变量**名称**引用（值不落库）。
    pub env: Vec<String>,
    /// 是否启用（禁用时不会启动进程）。
    pub enabled: bool,
    /// 工具白名单；空集表示“除 disabled 外全部”。
    pub enabled_tools: Vec<String>,
    /// 工具黑名单；与白名单冲突时黑名单优先。
    pub disabled_tools: Vec<String>,
    /// 审批策略（见 [`MCP_APPROVAL_REQUIRE_FOR_ALL`] 等）。
    pub approval_policy: String,
    /// `initialize` / `tools/list` 超时（毫秒）。
    pub request_timeout_ms: u64,
    /// `tools/call` 超时（毫秒）。
    pub call_timeout_ms: u64,
    /// 关闭时等待子进程退出的时长（毫秒）。
    pub shutdown_timeout_ms: u64,
    /// stdout 单帧字节上限。
    pub max_frame_bytes: u64,
    /// stdout 累计输出字节上限。
    pub max_total_output_bytes: u64,
    /// 同时在途请求上限。
    pub max_in_flight: u64,
    /// `tools/list` 最多翻页数。
    pub max_tools_list_pages: u64,
    /// `tools/list` 最多接受的工具数。
    pub max_tools: u64,
    /// 返回给模型的结果字符上限。
    pub max_result_chars: u64,
}

/// 一条落库的 MCP server 配置（`env` 只含变量名，不包含值）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerRecord {
    /// 所属租户。
    pub tenant_id: i64,
    /// server id。
    pub id: String,
    /// 可执行文件绝对路径。
    pub program: String,
    /// argv。
    pub args: Vec<String>,
    /// 环境变量名称引用（不是值）。
    pub env: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 工具白名单。
    pub enabled_tools: Vec<String>,
    /// 工具黑名单。
    pub disabled_tools: Vec<String>,
    /// 审批策略。
    pub approval_policy: String,
    /// `initialize` / `tools/list` 超时（毫秒）。
    pub request_timeout_ms: u64,
    /// `tools/call` 超时（毫秒）。
    pub call_timeout_ms: u64,
    /// 关闭等待时长（毫秒）。
    pub shutdown_timeout_ms: u64,
    /// stdout 单帧字节上限。
    pub max_frame_bytes: u64,
    /// stdout 累计输出字节上限。
    pub max_total_output_bytes: u64,
    /// 同时在途请求上限。
    pub max_in_flight: u64,
    /// `tools/list` 最多翻页数。
    pub max_tools_list_pages: u64,
    /// `tools/list` 最多接受的工具数。
    pub max_tools: u64,
    /// 返回给模型的结果字符上限。
    pub max_result_chars: u64,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl McpServerRecord {
    /// 转成审计用的元数据详情：只有计数、开关与策略，不含参数原文、环境变量名或值。
    pub fn audit_details(&self) -> Value {
        json!({
            "program_name": program_name(&self.program),
            "args_count": self.args.len(),
            "env_count": self.env.len(),
            "enabled": self.enabled,
            "enabled_tools_count": self.enabled_tools.len(),
            "disabled_tools_count": self.disabled_tools.len(),
            "approval_policy": self.approval_policy,
        })
    }
}

fn program_name(program: &str) -> String {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .chars()
        .take(128)
        .collect()
}

fn validate_tenant(tenant_id: i64) -> StoreResult<()> {
    if tenant_id <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {tenant_id}"
        )));
    }
    Ok(())
}

fn validate_actor(actor_user_id: &str) -> StoreResult<()> {
    if actor_user_id.trim().is_empty() || actor_user_id.chars().count() > 200 {
        return Err(StoreError::InvalidInput(
            "actor_user_id must be 1..=200 non-blank characters".to_owned(),
        ));
    }
    Ok(())
}

/// server id 是否符合引擎的 `[a-z0-9][a-z0-9_-]{0,31}` 约束。
pub fn is_valid_mcp_server_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MCP_SERVER_ID_MAX_CHARS
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

/// MCP 工具名是否符合引擎的 `[A-Za-z0-9_-]{1,128}` 约束。
pub fn is_valid_mcp_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MCP_TOOL_NAME_MAX_CHARS
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// 环境变量名是否合法（`[A-Za-z_][A-Za-z0-9_]*`，≤ 128 字节）。
pub fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MCP_ENV_NAME_MAX_CHARS
        && name.bytes().enumerate().all(|(index, byte)| {
            if index == 0 {
                byte.is_ascii_alphabetic() || byte == b'_'
            } else {
                byte.is_ascii_alphanumeric() || byte == b'_'
            }
        })
}

fn validate_string_list(
    field: &str,
    items: &[String],
    max_count: usize,
    max_chars: usize,
    max_bytes: usize,
) -> StoreResult<()> {
    if items.len() > max_count {
        return Err(StoreError::InvalidInput(format!(
            "MCP {field} exceeds {max_count} entries"
        )));
    }
    for item in items {
        if item.contains('\0') {
            return Err(StoreError::InvalidInput(format!(
                "MCP {field} entries must not contain NUL"
            )));
        }
        if item.chars().count() > max_chars {
            return Err(StoreError::InvalidInput(format!(
                "MCP {field} entry exceeds {max_chars} characters"
            )));
        }
    }
    let bytes = serde_json::to_vec(items)?;
    if bytes.len() > max_bytes {
        return Err(StoreError::InvalidInput(format!(
            "MCP {field} exceeds {max_bytes} serialized bytes"
        )));
    }
    Ok(())
}

fn validate_tool_list(field: &str, tools: &[String]) -> StoreResult<()> {
    validate_string_list(
        field,
        tools,
        MCP_TOOLS_MAX_COUNT,
        MCP_TOOL_NAME_MAX_CHARS,
        MCP_TOOLS_MAX_BYTES,
    )?;
    if tools.iter().any(|tool| !is_valid_mcp_tool_name(tool)) {
        return Err(StoreError::InvalidInput(format!(
            "MCP {field} contains an invalid tool name"
        )));
    }
    Ok(())
}

fn validate_range(field: &str, value: u64, min: u64, max: u64) -> StoreResult<()> {
    if !(min..=max).contains(&value) {
        return Err(StoreError::InvalidInput(format!(
            "MCP {field} must be within {min}..={max}, got {value}"
        )));
    }
    Ok(())
}

/// 校验一份创建 / 更新入参（不检查唯一性，也不读取环境变量值）。
pub fn validate_mcp_server_input(input: &McpServerInput) -> StoreResult<()> {
    if !is_valid_mcp_server_id(&input.id) {
        return Err(StoreError::InvalidInput(
            "MCP server id must be 1..=32 lowercase ASCII letters, digits, `-` or `_` and start with a letter or digit".to_owned(),
        ));
    }
    if input.program.contains('\0') {
        return Err(StoreError::InvalidInput(
            "MCP program must not contain NUL".to_owned(),
        ));
    }
    let program = input.program.trim();
    if program.is_empty() || program.chars().count() > MCP_PROGRAM_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "MCP program must be 1..={MCP_PROGRAM_MAX_CHARS} characters"
        )));
    }
    if !Path::new(program).is_absolute() {
        return Err(StoreError::InvalidInput(
            "MCP program must be an explicit absolute path".to_owned(),
        ));
    }
    validate_string_list(
        "args",
        &input.args,
        MCP_ARGS_MAX_COUNT,
        MCP_ARG_MAX_CHARS,
        MCP_ARGS_MAX_BYTES,
    )?;
    validate_string_list(
        "env",
        &input.env,
        MCP_ENV_MAX_COUNT,
        MCP_ENV_NAME_MAX_CHARS,
        MCP_TOOLS_MAX_BYTES,
    )?;
    if let Some(bad) = input.env.iter().find(|name| !is_valid_env_name(name)) {
        return Err(StoreError::InvalidInput(format!(
            "MCP env reference `{bad}` must be an environment variable name, not a value"
        )));
    }
    validate_tool_list("enabled_tools", &input.enabled_tools)?;
    validate_tool_list("disabled_tools", &input.disabled_tools)?;
    if !matches!(
        input.approval_policy.as_str(),
        MCP_APPROVAL_REQUIRE_FOR_ALL | MCP_APPROVAL_ALLOW_ANNOTATED_READ_ONLY
    ) {
        return Err(StoreError::InvalidInput(
            "MCP approval_policy must be require_for_all or allow_annotated_read_only".to_owned(),
        ));
    }
    validate_range(
        "request_timeout_ms",
        input.request_timeout_ms,
        MCP_REQUEST_TIMEOUT_MS_MIN,
        MCP_REQUEST_TIMEOUT_MS_MAX,
    )?;
    validate_range(
        "call_timeout_ms",
        input.call_timeout_ms,
        MCP_CALL_TIMEOUT_MS_MIN,
        MCP_CALL_TIMEOUT_MS_MAX,
    )?;
    validate_range(
        "shutdown_timeout_ms",
        input.shutdown_timeout_ms,
        MCP_SHUTDOWN_TIMEOUT_MS_MIN,
        MCP_SHUTDOWN_TIMEOUT_MS_MAX,
    )?;
    validate_range(
        "max_frame_bytes",
        input.max_frame_bytes,
        MCP_MAX_FRAME_BYTES_MIN,
        MCP_MAX_FRAME_BYTES_MAX,
    )?;
    validate_range(
        "max_total_output_bytes",
        input.max_total_output_bytes,
        MCP_MAX_TOTAL_OUTPUT_BYTES_MIN,
        MCP_MAX_TOTAL_OUTPUT_BYTES_MAX,
    )?;
    validate_range(
        "max_in_flight",
        input.max_in_flight,
        MCP_MAX_IN_FLIGHT_MIN,
        MCP_MAX_IN_FLIGHT_MAX,
    )?;
    validate_range(
        "max_tools_list_pages",
        input.max_tools_list_pages,
        MCP_MAX_TOOLS_LIST_PAGES_MIN,
        MCP_MAX_TOOLS_LIST_PAGES_MAX,
    )?;
    validate_range(
        "max_tools",
        input.max_tools,
        MCP_MAX_TOOLS_MIN,
        MCP_MAX_TOOLS_MAX,
    )?;
    validate_range(
        "max_result_chars",
        input.max_result_chars,
        MCP_MAX_RESULT_CHARS_MIN,
        MCP_MAX_RESULT_CHARS_MAX,
    )?;
    Ok(())
}

const MCP_SERVER_COLUMNS: &str = "tenant_id, id, program, args, env, enabled, enabled_tools, \
    disabled_tools, approval_policy, request_timeout_ms, call_timeout_ms, shutdown_timeout_ms, \
    max_frame_bytes, max_total_output_bytes, max_in_flight, max_tools_list_pages, max_tools, \
    max_result_chars, created_at, updated_at";

fn json_strings(items: &[String], field: &str) -> StoreResult<String> {
    // 再次确认数组元素都是字符串；这里只序列化已校验的 Vec<String>。
    let _ = field;
    Ok(serde_json::to_string(items)?)
}

fn parse_string_array(raw: &str, field: &str) -> StoreResult<Vec<String>> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| StoreError::InvalidInput(format!("stored MCP {field} is not valid JSON")))?;
    let array = value
        .as_array()
        .ok_or_else(|| StoreError::InvalidInput(format!("stored MCP {field} is not an array")))?;
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        let text = item.as_str().ok_or_else(|| {
            StoreError::InvalidInput(format!("stored MCP {field} contains a non-string entry"))
        })?;
        items.push(text.to_owned());
    }
    Ok(items)
}

fn parse_bool(value: i64, field: &str) -> StoreResult<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(StoreError::InvalidInput(format!(
            "stored MCP {field} is not a boolean"
        ))),
    }
}

fn parse_u64(value: i64, field: &str) -> StoreResult<u64> {
    u64::try_from(value)
        .map_err(|_| StoreError::InvalidInput(format!("stored MCP {field} is negative")))
}

type McpServerRow = (
    i64,
    String,
    String,
    String,
    String,
    i64,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
);

fn mcp_server_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpServerRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get(19)?,
    ))
}

fn mcp_server(row: McpServerRow) -> StoreResult<McpServerRecord> {
    let (
        tenant_id,
        id,
        program,
        args_raw,
        env_raw,
        enabled,
        enabled_tools_raw,
        disabled_tools_raw,
        approval_policy,
        request_timeout_ms,
        call_timeout_ms,
        shutdown_timeout_ms,
        max_frame_bytes,
        max_total_output_bytes,
        max_in_flight,
        max_tools_list_pages,
        max_tools,
        max_result_chars,
        created_at,
        updated_at,
    ) = row;
    let record = McpServerRecord {
        tenant_id,
        id,
        program,
        args: parse_string_array(&args_raw, "args")?,
        env: parse_string_array(&env_raw, "env")?,
        enabled: parse_bool(enabled, "enabled")?,
        enabled_tools: parse_string_array(&enabled_tools_raw, "enabled_tools")?,
        disabled_tools: parse_string_array(&disabled_tools_raw, "disabled_tools")?,
        approval_policy,
        request_timeout_ms: parse_u64(request_timeout_ms, "request_timeout_ms")?,
        call_timeout_ms: parse_u64(call_timeout_ms, "call_timeout_ms")?,
        shutdown_timeout_ms: parse_u64(shutdown_timeout_ms, "shutdown_timeout_ms")?,
        max_frame_bytes: parse_u64(max_frame_bytes, "max_frame_bytes")?,
        max_total_output_bytes: parse_u64(max_total_output_bytes, "max_total_output_bytes")?,
        max_in_flight: parse_u64(max_in_flight, "max_in_flight")?,
        max_tools_list_pages: parse_u64(max_tools_list_pages, "max_tools_list_pages")?,
        max_tools: parse_u64(max_tools, "max_tools")?,
        max_result_chars: parse_u64(max_result_chars, "max_result_chars")?,
        created_at,
        updated_at,
    };
    let input = McpServerInput {
        id: record.id.clone(),
        program: record.program.clone(),
        args: record.args.clone(),
        env: record.env.clone(),
        enabled: record.enabled,
        enabled_tools: record.enabled_tools.clone(),
        disabled_tools: record.disabled_tools.clone(),
        approval_policy: record.approval_policy.clone(),
        request_timeout_ms: record.request_timeout_ms,
        call_timeout_ms: record.call_timeout_ms,
        shutdown_timeout_ms: record.shutdown_timeout_ms,
        max_frame_bytes: record.max_frame_bytes,
        max_total_output_bytes: record.max_total_output_bytes,
        max_in_flight: record.max_in_flight,
        max_tools_list_pages: record.max_tools_list_pages,
        max_tools: record.max_tools,
        max_result_chars: record.max_result_chars,
    };
    validate_mcp_server_input(&input).map_err(|error| {
        StoreError::InvalidInput(format!(
            "stored MCP server configuration is invalid: {error}"
        ))
    })?;
    Ok(record)
}

fn insert_mcp_audit(
    tx: &Transaction<'_>,
    tenant_id: i64,
    actor_user_id: &str,
    action: &str,
    record: &McpServerRecord,
    created_at: i64,
) -> StoreResult<()> {
    // 审计详情只允许对象；先脱敏并校验大小，再与配置写入放在同一事务里。
    let details = sanitize_audit_details(&record.audit_details())?;
    let details_text = serde_json::to_string(&details)?;
    if details_text.len() > AUDIT_DETAILS_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "MCP audit details exceed {AUDIT_DETAILS_MAX_BYTES} bytes"
        )));
    }
    tx.execute(
        "INSERT INTO audit_events
             (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            crate::store::new_id(),
            tenant_id,
            actor_user_id,
            action,
            AUDIT_TARGET_MCP_SERVER,
            record.id,
            details_text,
            created_at,
        ],
    )?;
    Ok(())
}

impl SqliteStore {
    /// 列出当前租户的全部 MCP server 配置（按 id 升序）。
    pub fn list_mcp_servers(&self, tenant_id: i64) -> StoreResult<Vec<McpServerRecord>> {
        validate_tenant(tenant_id)?;
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers WHERE tenant_id = ?1 ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![tenant_id], mcp_server_from_row)?;
        let mut servers = Vec::new();
        for row in rows {
            servers.push(mcp_server(row?)?);
        }
        Ok(servers)
    }

    /// 读取当前租户的一个 MCP server 配置；不存在或属于其他租户返回 `None`。
    pub fn get_mcp_server(&self, tenant_id: i64, id: &str) -> StoreResult<Option<McpServerRecord>> {
        validate_tenant(tenant_id)?;
        if !is_valid_mcp_server_id(id) {
            return Ok(None);
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers WHERE tenant_id = ?1 AND id = ?2"
        );
        let row = conn
            .query_row(&sql, params![tenant_id, id], mcp_server_from_row)
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(StoreError::Sqlite(other)),
            })?;
        match row {
            Some(row) => Ok(Some(mcp_server(row)?)),
            None => Ok(None),
        }
    }

    /// 创建 MCP server 配置，并在同一事务内写一条 `admin.mcp_server.created` 审计。
    ///
    /// 重复 id 返回 [`StoreError::Conflict`]；达到租户上限也返回 Conflict。入参非法返回
    /// [`StoreError::InvalidInput`]，不写任何数据或审计。
    pub fn create_mcp_server(
        &self,
        tenant_id: i64,
        actor_user_id: &str,
        input: &McpServerInput,
    ) -> StoreResult<McpServerRecord> {
        validate_tenant(tenant_id)?;
        validate_actor(actor_user_id)?;
        validate_mcp_server_input(input)?;
        let now = now_ms();
        let args = json_strings(&input.args, "args")?;
        let env = json_strings(&input.env, "env")?;
        let enabled_tools = json_strings(&input.enabled_tools, "enabled_tools")?;
        let disabled_tools = json_strings(&input.disabled_tools, "disabled_tools")?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM mcp_servers WHERE tenant_id = ?1 AND id = ?2",
                params![tenant_id, input.id],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        if existing.is_some() {
            return Err(StoreError::Conflict(format!(
                "MCP server `{}` already exists",
                input.id
            )));
        }
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM mcp_servers WHERE tenant_id = ?1",
            params![tenant_id],
            |row| row.get(0),
        )?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= MCP_SERVERS_MAX_PER_TENANT {
            return Err(StoreError::Conflict(
                "too many MCP servers for this tenant".to_owned(),
            ));
        }
        tx.execute(
            "INSERT INTO mcp_servers
                 (tenant_id, id, program, args, env, enabled, enabled_tools, disabled_tools,
                  approval_policy, request_timeout_ms, call_timeout_ms, shutdown_timeout_ms,
                  max_frame_bytes, max_total_output_bytes, max_in_flight, max_tools_list_pages,
                  max_tools, max_result_chars, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20)",
            params![
                tenant_id,
                input.id,
                input.program.trim(),
                args,
                env,
                if input.enabled { 1_i64 } else { 0_i64 },
                enabled_tools,
                disabled_tools,
                input.approval_policy,
                i64::try_from(input.request_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.call_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.shutdown_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.max_frame_bytes).unwrap_or(i64::MAX),
                i64::try_from(input.max_total_output_bytes).unwrap_or(i64::MAX),
                i64::try_from(input.max_in_flight).unwrap_or(i64::MAX),
                i64::try_from(input.max_tools_list_pages).unwrap_or(i64::MAX),
                i64::try_from(input.max_tools).unwrap_or(i64::MAX),
                i64::try_from(input.max_result_chars).unwrap_or(i64::MAX),
                now,
                now,
            ],
        )?;
        let record = read_mcp_server_tx(&tx, tenant_id, &input.id)?;
        insert_mcp_audit(
            &tx,
            tenant_id,
            actor_user_id,
            AUDIT_ACTION_MCP_SERVER_CREATED,
            &record,
            now,
        )?;
        tx.commit()?;
        Ok(record)
    }

    /// 全量更新当前租户的一个 MCP server 配置，并在同一事务内写一条
    /// `admin.mcp_server.updated` 审计。不存在或属于其他租户返回 [`StoreError::NotFound`]。
    pub fn update_mcp_server(
        &self,
        tenant_id: i64,
        actor_user_id: &str,
        input: &McpServerInput,
    ) -> StoreResult<McpServerRecord> {
        validate_tenant(tenant_id)?;
        validate_actor(actor_user_id)?;
        validate_mcp_server_input(input)?;
        let now = now_ms();
        let args = json_strings(&input.args, "args")?;
        let env = json_strings(&input.env, "env")?;
        let enabled_tools = json_strings(&input.enabled_tools, "enabled_tools")?;
        let disabled_tools = json_strings(&input.disabled_tools, "disabled_tools")?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT created_at, updated_at FROM mcp_servers WHERE tenant_id = ?1 AND id = ?2",
                params![tenant_id, input.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(StoreError::Sqlite(other)),
            })?;
        let Some((created_at, previous_updated_at)) = existing else {
            return Err(StoreError::not_found("mcp_server", &input.id));
        };
        let updated_at = now
            .max(previous_updated_at.saturating_add(1))
            .max(created_at);
        tx.execute(
            "UPDATE mcp_servers SET
                 program = ?3, args = ?4, env = ?5, enabled = ?6, enabled_tools = ?7,
                 disabled_tools = ?8, approval_policy = ?9, request_timeout_ms = ?10,
                 call_timeout_ms = ?11, shutdown_timeout_ms = ?12, max_frame_bytes = ?13,
                 max_total_output_bytes = ?14, max_in_flight = ?15, max_tools_list_pages = ?16,
                 max_tools = ?17, max_result_chars = ?18, updated_at = ?19
             WHERE tenant_id = ?1 AND id = ?2",
            params![
                tenant_id,
                input.id,
                input.program.trim(),
                args,
                env,
                if input.enabled { 1_i64 } else { 0_i64 },
                enabled_tools,
                disabled_tools,
                input.approval_policy,
                i64::try_from(input.request_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.call_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.shutdown_timeout_ms).unwrap_or(i64::MAX),
                i64::try_from(input.max_frame_bytes).unwrap_or(i64::MAX),
                i64::try_from(input.max_total_output_bytes).unwrap_or(i64::MAX),
                i64::try_from(input.max_in_flight).unwrap_or(i64::MAX),
                i64::try_from(input.max_tools_list_pages).unwrap_or(i64::MAX),
                i64::try_from(input.max_tools).unwrap_or(i64::MAX),
                i64::try_from(input.max_result_chars).unwrap_or(i64::MAX),
                updated_at,
            ],
        )?;
        let record = read_mcp_server_tx(&tx, tenant_id, &input.id)?;
        insert_mcp_audit(
            &tx,
            tenant_id,
            actor_user_id,
            AUDIT_ACTION_MCP_SERVER_UPDATED,
            &record,
            updated_at,
        )?;
        tx.commit()?;
        Ok(record)
    }

    /// 删除当前租户的一个 MCP server 配置，并在同一事务内写一条
    /// `admin.mcp_server.deleted` 审计。不存在或属于其他租户返回 [`StoreError::NotFound`]。
    pub fn delete_mcp_server(
        &self,
        tenant_id: i64,
        actor_user_id: &str,
        id: &str,
    ) -> StoreResult<McpServerRecord> {
        validate_tenant(tenant_id)?;
        validate_actor(actor_user_id)?;
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = read_mcp_server_tx(&tx, tenant_id, id)?;
        tx.execute(
            "DELETE FROM mcp_servers WHERE tenant_id = ?1 AND id = ?2",
            params![tenant_id, id],
        )?;
        insert_mcp_audit(
            &tx,
            tenant_id,
            actor_user_id,
            AUDIT_ACTION_MCP_SERVER_DELETED,
            &record,
            now,
        )?;
        tx.commit()?;
        Ok(record)
    }
}

fn read_mcp_server_tx(
    tx: &Transaction<'_>,
    tenant_id: i64,
    id: &str,
) -> StoreResult<McpServerRecord> {
    let sql =
        format!("SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers WHERE tenant_id = ?1 AND id = ?2");
    let row = tx
        .query_row(&sql, params![tenant_id, id], mcp_server_from_row)
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => StoreError::not_found("mcp_server", id),
            other => StoreError::Sqlite(other),
        })?;
    mcp_server(row)
}
