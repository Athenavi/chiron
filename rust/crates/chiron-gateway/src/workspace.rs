//! 受鉴权的工作区只读路由（文件树与文本预览）。
//!
//! 路由由 [`mod@crate::router`] 注册在 `workspace_path` 下：
//! - `GET <workspace_path>/tree?path=&depth=&limit=`：列出工作区相对目录；
//! - `GET <workspace_path>/file?path=`：读取 UTF-8 文本文件。
//!
//! 安全边界：
//! - 必须持有有效 Bearer 令牌且当前角色拥有 `chat:read`（401/403）；
//! - 只操作 [`AppState::with_workspace`] 注入的根目录；未注入时返回 503
//!   `workspace_unavailable`，不回退到数据目录、进程当前目录或任何请求方提供的本机路径；
//! - 所有路径都是工作区相对路径，由 `chiron_engine::workspace::Workspace` 的 `safe_join`、
//!   canonicalize 与符号链接/目录联接逃逸检查约束：越界或逃逸 400，不存在 404，
//!   超过读取上限 413，二进制/非 UTF-8/非普通文件 415，其他 I/O 失败 500；
//! - 错误响应只包含固定文案，不含宿主机绝对路径或文件内容；成功响应只包含工作区相对
//!   路径与被请求文件的内容；
//! - **产品边界**：工作区是部署级共享资源，不是按用户/租户隔离的项目表。所有拥有
//!   `chat:read` 的已认证用户看到同一配置根目录；多用户部署必须把该根目录视为共享数据。
//!   接口不提供“列出本机目录”或“选择其他根目录”的能力。

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_engine::workspace::{
    LIST_DEFAULT_DEPTH, LIST_DEFAULT_LIMIT, LIST_MAX_DEPTH, LIST_MAX_LIMIT, WorkspaceAccessError,
};

use crate::AppState;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_FILE_NOT_TEXT, ERROR_CODE_FILE_TOO_LARGE,
    ERROR_CODE_INTERNAL, ERROR_CODE_INVALID_WORKSPACE_PATH, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_WORKSPACE_UNAVAILABLE, ERROR_MESSAGE_FILE_NOT_TEXT, ERROR_MESSAGE_FILE_TOO_LARGE,
    ERROR_MESSAGE_INTERNAL, ERROR_MESSAGE_INVALID_WORKSPACE_PATH,
    ERROR_MESSAGE_INVALID_WORKSPACE_QUERY, ERROR_MESSAGE_NOT_FOUND,
    ERROR_MESSAGE_WORKSPACE_UNAVAILABLE,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{require_permission, success_json};

/// `GET <workspace_path>/tree`：列出当前部署工作区的目录。
///
/// 查询参数：
/// - `path`：工作区相对目录，缺省为 `.`（工作区根目录）；显式空串按非法工作区路径拒绝；
/// - `depth`：1–3，缺省 1；
/// - `limit`：1–500，缺省 100。
///
/// 状态码：200 + 列举结果；400 `invalid_workspace_path`（路径越界/非法或符号链接逃逸）或
/// `bad_request`（depth/limit 非法）；401 未认证；403 缺少 `chat:read`；404 目录不存在；
/// 413 结果无法在结果字节上限内返回；500 I/O 失败；503 部署未配置工作区。
pub(crate) async fn list_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    let (path, depth, limit) = match parse_tree_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    match workspace.list_entries(&path, depth, limit) {
        Ok(listing) => success_json(StatusCode::OK, listing),
        Err(error) => workspace_access_error(error),
    }
}

/// `GET <workspace_path>/file`：读取当前部署工作区中的一个 UTF-8 文本文件。
///
/// 查询参数 `path` 必填且必须是非空的工作区相对路径。成功返回
/// `{"success":true,"data":{"path","content","bytes","limit"}}`。
///
/// 状态码：200 文件内容；400 `invalid_workspace_path`（越界/非法/符号链接逃逸）或
/// `bad_request`（缺少 `path`）；401 未认证；403 缺少 `chat:read`；404 文件不存在；
/// 413 `file_too_large`；415 `file_not_text`（二进制、非 UTF-8 或非普通文件）；
/// 500 I/O 失败；503 部署未配置工作区。
pub(crate) async fn read_workspace_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    let Some(path) = params.get("path").filter(|path| !path.is_empty()) else {
        return invalid_workspace_query();
    };
    match workspace.read_text_file(path) {
        Ok(file) => success_json(StatusCode::OK, file),
        Err(error) => workspace_access_error(error),
    }
}

/// 解析并校验目录列举查询参数；`path` 缺省为工作区根 `.`。
fn parse_tree_query(params: &HashMap<String, String>) -> Result<(String, usize, usize), Response> {
    let path = match params.get("path") {
        Some(path) if path.is_empty() => return Err(invalid_workspace_path()),
        Some(path) => path.clone(),
        None => ".".to_owned(),
    };
    let depth = parse_bounded(params.get("depth"), LIST_DEFAULT_DEPTH, LIST_MAX_DEPTH)
        .ok_or_else(invalid_workspace_query)?;
    let limit = parse_bounded(params.get("limit"), LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT)
        .ok_or_else(invalid_workspace_query)?;
    Ok((path, depth, limit))
}

/// 解析一个可选的正整数查询参数：缺省取 `default`，越界/非整数返回 `None`。
fn parse_bounded(raw: Option<&String>, default: usize, max: usize) -> Option<usize> {
    match raw {
        None => Some(default),
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=max).contains(value)),
    }
}

/// 把 engine 的访问错误映射成网关状态码；不携带宿主机路径或底层 I/O 文案。
fn workspace_access_error(error: WorkspaceAccessError) -> Response {
    match error {
        WorkspaceAccessError::InvalidPath(_) | WorkspaceAccessError::InvalidArgument(_) => {
            invalid_workspace_path()
        }
        WorkspaceAccessError::NotFound(_) => error_response(
            StatusCode::NOT_FOUND,
            ERROR_CODE_NOT_FOUND,
            ERROR_MESSAGE_NOT_FOUND,
        ),
        WorkspaceAccessError::TooLarge(_) => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ERROR_CODE_FILE_TOO_LARGE,
            ERROR_MESSAGE_FILE_TOO_LARGE,
        ),
        WorkspaceAccessError::NotText(_) => error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ERROR_CODE_FILE_NOT_TEXT,
            ERROR_MESSAGE_FILE_NOT_TEXT,
        ),
        WorkspaceAccessError::Io(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            ERROR_CODE_INTERNAL,
            ERROR_MESSAGE_INTERNAL,
        ),
    }
}

/// 503 `workspace_unavailable`：部署没有配置工作区。
fn workspace_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_WORKSPACE_UNAVAILABLE,
        ERROR_MESSAGE_WORKSPACE_UNAVAILABLE,
    )
}

/// 400 `invalid_workspace_path`：路径非法或经符号链接/目录联接逃出工作区。
fn invalid_workspace_path() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_INVALID_WORKSPACE_PATH,
        ERROR_MESSAGE_INVALID_WORKSPACE_PATH,
    )
}

/// 400 `bad_request`：查询参数缺失或 depth/limit 非法。
fn invalid_workspace_query() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_WORKSPACE_QUERY,
    )
}
