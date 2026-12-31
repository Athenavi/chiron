//! 受鉴权的工作区路由（文件树、文本预览与文本保存）。
//!
//! 路由由 [`mod@crate::router`] 注册在 `workspace_path` 下：
//! - `GET <workspace_path>/tree?path=&depth=&limit=`：列出工作区相对目录；
//! - `GET <workspace_path>/file?path=`：读取 UTF-8 文本文件；
//! - `PUT <workspace_path>/file?path=`：原子替换一个已存在的 UTF-8 文本文件，请求体为
//!   `{"content":"..."}`，成功返回保存后重新读取的真实文件内容。
//!
//! 安全边界：
//! - 读取必须持有有效 Bearer 令牌且当前角色拥有 `chat:read`，写入需要 `chat:write`
//!   （401/403）；
//! - 只操作 [`AppState::with_workspace`] 注入的根目录；未注入时返回 503
//!   `workspace_unavailable`，不回退到数据目录、进程当前目录或任何请求方提供的本机路径；
//! - 所有路径都是工作区相对路径，由 `chiron_engine::workspace::Workspace` 的 `safe_join`、
//!   canonicalize 与符号链接/目录联接逃逸检查约束：越界或逃逸 400，不存在 404，
//!   超过读取上限 413，二进制/非 UTF-8/非普通文件 415，其他 I/O 失败 500；
//! - 写入只允许替换已存在、可读的 UTF-8 文本普通文件，不创建文件或目录；目标及其任何
//!   祖先为符号链接/目录联接时拒绝写入；内容必须是 UTF-8 文本（JSON 字符串保证合法
//!   UTF-8，另拒绝 NUL 字节）且不超过引擎写入上限 [`WRITE_FILE_MAX_BYTES`]（256 KiB）；
//!   写入先落到同目录临时文件，`fsync` 后 `rename` 覆盖目标，失败时清理临时文件；
//! - 错误响应只包含固定文案，不含宿主机绝对路径或文件内容；成功响应只包含工作区相对
//!   路径与被请求文件的内容；
//! - **产品边界**：工作区是部署级共享资源，不是按用户/租户隔离的项目表。所有拥有
//!   `chat:read` 的已认证用户看到同一配置根目录；多用户部署必须把该根目录视为共享数据。
//!   接口不提供“列出本机目录”或“选择其他根目录”的能力。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_engine::workspace::{
    LIST_DEFAULT_DEPTH, LIST_DEFAULT_LIMIT, LIST_MAX_DEPTH, LIST_MAX_LIMIT, WRITE_FILE_MAX_BYTES,
    WorkspaceAccessError,
};
use serde::Deserialize;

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
use crate::router::{parse_required_body, read_json_body, require_permission, success_json};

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

/// `PUT <workspace_path>/file?path=`：原子替换工作区中一个已存在的 UTF-8 文本文件。
///
/// 请求体是 JSON 对象 `{"content":"..."}`。只有拥有 `chat:write` 的已认证用户可写入。
/// 成功返回 `{"success":true,"data":{"path","content","bytes","limit"}}`，其中 `content`
/// 与 `bytes` 来自写入后对真实文件的重新读取，而不是请求体的回显。
///
/// 状态码：200 保存成功；400 `invalid_workspace_path`（路径越界/非法/符号链接逃逸）或
/// `bad_request`（缺少/非法查询参数或请求体）；401 未认证；403 缺少 `chat:write`；
/// 404 目标文件不存在；413 `file_too_large`（内容超过写入上限）或 `payload_too_large`
/// （请求体超过网关上限）；415 `file_not_text`（目标不是文本文件，或内容含 NUL）；
/// 500 I/O 失败；503 部署未配置工作区。本接口不创建文件、目录或符号链接，也不接受
/// 绝对路径、`..`、shell 或任意宿主机路径。
pub(crate) async fn write_workspace_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    let Some(path) = params.get("path").filter(|path| !path.is_empty()) else {
        return invalid_workspace_query();
    };
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let payload: WriteWorkspaceFileRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match workspace.write_text_file(path, &payload.content) {
        Ok(file) => success_json(StatusCode::OK, file),
        Err(error) => workspace_access_error(error),
    }
}

/// 写入请求体；`deny_unknown_fields` 拒绝内容之外的任何字段。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteWorkspaceFileRequest {
    /// 完整的新文件内容（UTF-8 文本）。
    content: String,
}

/// 工作区写入的网关侧守卫与原子写入（不创建文件或目录）。
trait WorkspaceWriteExt {
    /// 原子替换 `rel` 指向的已存在文本文件并返回写入后重新读取的文件。
    fn write_text_file(
        &self,
        rel: &str,
        content: &str,
    ) -> Result<chiron_engine::workspace::WorkspaceTextFile, WorkspaceAccessError>;
}

impl WorkspaceWriteExt for chiron_engine::workspace::Workspace {
    fn write_text_file(
        &self,
        rel: &str,
        content: &str,
    ) -> Result<chiron_engine::workspace::WorkspaceTextFile, WorkspaceAccessError> {
        if content.len() > WRITE_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot write '{rel}': content is too large ({} bytes; limit is {WRITE_FILE_MAX_BYTES} bytes)",
                content.len()
            )));
        }
        if content.contains('\0') {
            return Err(WorkspaceAccessError::NotText(format!(
                "cannot write '{rel}': content must not contain NUL bytes"
            )));
        }

        // 复用引擎的公开读取守卫：相对路径词法校验、工作区边界、符号链接逃逸、
        // 普通文件、大小上限与 UTF-8/NUL 校验都在这里完成。
        self.read_text_file(rel)?;

        let root = self.root();
        let target = write_target(root, rel)?;
        reject_linked_components(root, &target)?;
        atomic_write_text(&target, content)
            .map_err(|error| WorkspaceAccessError::Io(format!("cannot write '{rel}': {error}")))?;

        // 返回真实落盘后的内容，而不是把请求体当作成功结果回显。
        self.read_text_file(rel)
    }
}

/// 把已由引擎守卫确认过的相对路径映射成工作区内的词法目标路径。
///
/// 这里再次拒绝绝对路径、盘符、`..`、NUL、NTFS 流分隔符与 Windows 保留设备名；不创建
/// 任何目录，只做词法拼接。调用前仍会做真实组件检查与引擎读取校验。
fn write_target(root: &Path, rel: &str) -> Result<PathBuf, WorkspaceAccessError> {
    let invalid = || {
        WorkspaceAccessError::InvalidPath(format!(
            "cannot write '{rel}': path must be a relative file path inside the workspace"
        ))
    };
    if rel.is_empty()
        || rel.contains('\0')
        || has_drive_prefix(rel)
        || rel.starts_with('/')
        || rel.starts_with('\\')
    {
        return Err(invalid());
    }
    let mut target = root.to_path_buf();
    let mut segments = 0usize;
    for segment in rel.split(['/', '\\']) {
        match segment {
            "" | "." => continue,
            ".." => return Err(invalid()),
            name => {
                if name.contains(':') || is_reserved_device_name(name) {
                    return Err(invalid());
                }
                target.push(name);
                segments += 1;
            }
        }
    }
    if segments == 0 {
        return Err(invalid());
    }
    Ok(target)
}

fn has_drive_prefix(raw: &str) -> bool {
    let mut chars = raw.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    )
}

fn is_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let stem = stem.trim().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || is_numbered_device(&stem, "COM")
        || is_numbered_device(&stem, "LPT")
}

fn is_numbered_device(stem: &str, prefix: &str) -> bool {
    match stem.strip_prefix(prefix) {
        Some(rest) => rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'),
        None => false,
    }
}

/// 拒绝目标路径中任何已存在的符号链接/目录联接组件，并确认目标是普通文件。
fn reject_linked_components(root: &Path, target: &Path) -> Result<(), WorkspaceAccessError> {
    let relative = target.strip_prefix(root).map_err(|_| {
        WorkspaceAccessError::InvalidPath("write target escapes the workspace".to_owned())
    })?;
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(WorkspaceAccessError::InvalidPath(
                "write target must not contain non-normal components".to_owned(),
            ));
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                WorkspaceAccessError::NotFound("write target does not exist".to_owned())
            } else {
                WorkspaceAccessError::Io("cannot inspect write target".to_owned())
            }
        })?;
        if metadata.file_type().is_symlink() {
            return Err(WorkspaceAccessError::InvalidPath(
                "refusing to write through or over a symbolic link or junction".to_owned(),
            ));
        }
        if components.peek().is_some() && !metadata.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(
                "write target parent is not a directory".to_owned(),
            ));
        }
        if components.peek().is_none() && !metadata.is_file() {
            return Err(WorkspaceAccessError::InvalidPath(
                "write target is not a regular file".to_owned(),
            ));
        }
    }
    Ok(())
}

/// 同目录临时文件 → 写入 → 尽力 fsync → rename 覆盖目标；失败时清理临时文件。
fn atomic_write_text(target: &Path, content: &str) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no parent"))?;
    let file_name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no file name"))?;
    let base = file_name.to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut last_error = None;
    for attempt in 0..8u32 {
        let temp_path = parent.join(format!(
            ".{base}.tmp-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let write_result = (|| -> io::Result<()> {
            file.write_all(content.as_bytes())?;
            // 尽力 fsync：部分文件系统不支持，不因此判定写入失败。
            let _ = file.sync_all();
            drop(file);
            fs::rename(&temp_path, target)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        return write_result;
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot allocate a temporary write file",
        )
    }))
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
