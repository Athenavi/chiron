//! 受鉴权的工作区路由（文件树、文本预览/保存、目录搜索与只读 Git 状态/差异）。
//!
//! 路由由 [`mod@crate::router`] 注册在 `workspace_path` 下：
//! - `GET <workspace_path>/tree?path=&depth=&limit=`：列出工作区相对目录；
//! - `GET <workspace_path>/file?path=`：读取 UTF-8 文本文件；
//! - `PUT <workspace_path>/file?path=`：原子替换一个已存在的 UTF-8 文本文件，请求体为
//!   `{"content":"..."}`，成功返回保存后重新读取的真实文件内容。
//! - `POST <workspace_path>/file?path=`：创建新 UTF-8 文本文件（不覆盖），请求体为
//!   `{"content":"..."}`；内容为空串即新建空文件。201 返回新文件内容，已存在 409。
//! - `POST <workspace_path>/directory?path=`：创建单个新目录（不覆盖），父目录必须已存在。
//! - `POST <workspace_path>/rename`：请求体 `{"from":"...","to":"..."}`，同一工作区内移动
//!   普通文件或目录，不覆盖目标，不代表符号链接，不把目录移入自身。
//! - `POST <workspace_path>/delete`：请求体 `{"path":"..."}`，永久删除一个普通文件或空目录；
//!   拒绝工作区根、敏感路径、符号链接/目录联接与非空目录。没有回收站/checkpoint 回收。
//! - `GET <workspace_path>/search?query=&path=&depth=&limit=&case_sensitive=`：按字面量搜索
//!   工作区相对路径下的文件名与 UTF-8 文本内容；
//! - `GET <workspace_path>/git/status`：只读 Git 状态（分支、HEAD、变更条目）；
//! - `GET <workspace_path>/git/diff?staged=true|false`：只读统一 diff（缺省为未暂存差异）。
//!
//! 安全边界：
//! - 读取必须持有有效 Bearer 令牌且当前角色拥有 `chat:read`，写入需要 `chat:write`
//!   （401/403）；
//! - 只操作 [`AppState::with_workspace`] 注入的根目录；未注入时返回 503
//!   `workspace_unavailable`，不回退到数据目录、进程当前目录或任何请求方提供的本机路径；
//! - 所有路径都是工作区相对路径，由 `chiron_engine::workspace::Workspace` 的 `safe_join`、
//!   canonicalize 与符号链接/目录联接逃逸检查约束：越界或逃逸 400，不存在 404，
//!   超过读取上限 413，二进制/非 UTF-8/非普通文件 415，其他 I/O 失败 500；
//! - 读/列举/搜索与所有写操作复用引擎共享的敏感路径 helper：`.git`、`.ssh` 等目录，
//!   `.env`/`.env.*`、`id_rsa*`、`credentials*`、`secrets.*`、点文件凭据与私钥/密钥库扩展名
//!   在任意深度被拒绝；目录列举隐藏敏感项，Git 状态隐藏敏感条目，Git diff 在 git pathspec
//!   中排除敏感路径；
//! - `PUT` 只允许替换已存在、可读的 UTF-8 文本普通文件；新增的文件管理路由不覆盖既有
//!   目标（创建使用引擎的原子 create-new，已存在 409 `already_exists`）；所有写操作都拒绝
//!   目标及其任何祖先为符号链接/目录联接、敏感路径与工作区根本身；内容必须是 UTF-8 文本
//!   （JSON 字符串保证合法 UTF-8，另拒绝 NUL 字节）且不超过引擎写入上限 256 KiB；`PUT`
//!   直接复用引擎的 [`chiron_engine::workspace::Workspace::write_text_file`]，不另写文件；
//!   删除只接受普通文件或空目录，
//!   非空目录 409 `not_empty`，执行的是真实永久删除（无 checkpoint 可安全获取）；
//! - 错误响应只包含固定文案，不含宿主机绝对路径或文件内容；成功响应只包含工作区相对
//!   路径与被请求文件的内容；
//! - 搜索复用引擎的 [`chiron_engine::workspace::Workspace::search_files`]：只接受工作区相对
//!   路径，跳过符号链接/目录联接，跳过二进制/非 UTF-8/超限文件，并完全跳过敏感路径
//!   （`.git`、`.ssh`、`.env`、私钥、凭据与密钥库等），匹配行与路径都不含宿主机绝对路径；
//! - Git 路由复用引擎的 [`chiron_engine::workspace::Workspace::git_status`] /
//!   [`chiron_engine::workspace::Workspace::git_diff`]：固定只读子命令、不经过 shell、超时与
//!   输出上限、仓库顶层必须等于工作区根；无 git 返回 503 `git_unavailable`，非仓库（含只
//!   覆盖外层仓库的工作区）返回 409 `not_a_git_repository`，超时 504 `git_timeout`，输出
//!   过大 413 `file_too_large`；敏感路径不会出现在 Git 状态条目或 diff 内容中；不提供任何
//!   Git 写操作，也不回显 stderr；
//! - **产品边界**：工作区是部署级共享资源，不是按用户/租户隔离的项目表。所有拥有
//!   `chat:read` 的已认证用户看到同一配置根目录；多用户部署必须把该根目录视为共享数据。
//!   接口不提供“列出本机目录”或“选择其他根目录”的能力。

use std::collections::HashMap;

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_engine::workspace::{
    LIST_DEFAULT_DEPTH, LIST_DEFAULT_LIMIT, LIST_MAX_DEPTH, LIST_MAX_LIMIT, SEARCH_DEFAULT_DEPTH,
    SEARCH_DEFAULT_LIMIT, SEARCH_MAX_DEPTH, SEARCH_MAX_LIMIT, SEARCH_MAX_QUERY_BYTES,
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

/// 503 错误码：本机没有可用的 git，或 git 无法检查该工作区仓库。
pub const ERROR_CODE_GIT_UNAVAILABLE: &str = "git_unavailable";
/// 503 文案：Git 不可用。
pub const ERROR_MESSAGE_GIT_UNAVAILABLE: &str =
    "git is unavailable or cannot inspect the workspace repository";
/// 409 错误码：工作区不是 git 仓库，或仓库根不在工作区根。
pub const ERROR_CODE_NOT_A_GIT_REPOSITORY: &str = "not_a_git_repository";
/// 409 文案：工作区不是 Git 仓库。
pub const ERROR_MESSAGE_NOT_A_GIT_REPOSITORY: &str = "workspace is not a git repository";
/// 504 错误码：只读 git 命令超时。
pub const ERROR_CODE_GIT_TIMEOUT: &str = "git_timeout";
/// 504 文案：Git 命令超时。
pub const ERROR_MESSAGE_GIT_TIMEOUT: &str = "git command timed out";
/// 409 错误码：目标已存在（创建或重命名拒绝覆盖）。
pub const ERROR_CODE_ALREADY_EXISTS: &str = "already_exists";
/// 409 文案：目标已存在。
pub const ERROR_MESSAGE_ALREADY_EXISTS: &str = "workspace entry already exists";
/// 409 错误码：目录非空，拒绝删除。
pub const ERROR_CODE_NOT_EMPTY: &str = "not_empty";
/// 409 文案：目录非空。
pub const ERROR_MESSAGE_NOT_EMPTY: &str = "workspace directory is not empty";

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

/// `GET <workspace_path>/search`：在工作区内按字面量搜索文件名与 UTF-8 文本内容。
///
/// 查询参数：
/// - `query`：必填、非空的字面量子串，最多 [`SEARCH_MAX_QUERY_BYTES`] 字节，不含 NUL/换行；
/// - `path`：工作区相对目录或文件，缺省为 `.`（工作区根）；显式空串按非法工作区路径拒绝；
/// - `depth`：`0..=SEARCH_MAX_DEPTH`，缺省 8（0 只扫描起始目录下的直接文件）；
/// - `limit`：`1..=SEARCH_MAX_LIMIT`，缺省 50；
/// - `case_sensitive`：`true` / `false`，缺省 `false`。
///
/// 成功返回 `{"success":true,"data":{"query","path","depth","limit","case_sensitive",
/// "matches":[{"kind":"name"|"content","path","line"?,"text"?}],"truncated","files_scanned"}}`，
/// 其中 `path` 与每个 `matches[].path` 都是工作区相对路径。二进制/非 UTF-8/超过 512 KiB
/// 的文件只可能被文件名匹配，不读取内容；符号链接/目录联接与敏感路径（`.git`、`.ssh`、
/// `.env`、私钥、凭据等）被完整跳过。
///
/// 状态码：200 搜索结果；400 `bad_request`（查询/深度/上限/布尔参数非法或缺失）或
/// `invalid_workspace_path`（路径越界/非法、符号链接逃逸、显式指向敏感路径）；401 未认证；
/// 403 缺少 `chat:read`；404 起始路径不存在；413 结果超过结果字节上限；500 I/O 失败；
/// 503 部署未配置工作区。
pub(crate) async fn search_workspace(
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
    let Some(query) = params.get("query") else {
        return invalid_workspace_query();
    };
    if query.is_empty()
        || query.len() > SEARCH_MAX_QUERY_BYTES
        || query.contains(['\0', '\n', '\r'])
    {
        return invalid_workspace_query();
    }
    let path = match params.get("path") {
        Some(path) if path.is_empty() => return invalid_workspace_path(),
        Some(path) => path.as_str(),
        None => ".",
    };
    let Some(depth) =
        parse_bounded_nonnegative(params.get("depth"), SEARCH_DEFAULT_DEPTH, SEARCH_MAX_DEPTH)
    else {
        return invalid_workspace_query();
    };
    let Some(limit) = parse_bounded(params.get("limit"), SEARCH_DEFAULT_LIMIT, SEARCH_MAX_LIMIT)
    else {
        return invalid_workspace_query();
    };
    let case_sensitive = match params.get("case_sensitive").map(String::as_str) {
        None => false,
        Some("true") => true,
        Some("false") => false,
        Some(_) => return invalid_workspace_query(),
    };
    match workspace.search_files(path, query, case_sensitive, depth, limit) {
        Ok(results) => success_json(StatusCode::OK, results),
        Err(error) => workspace_access_error(error),
    }
}

/// `GET <workspace_path>/git/status`：只读返回工作区仓库的分支、HEAD 与变更条目。
///
/// 成功返回 `{"success":true,"data":{"branch","head","detached","clean",
/// "entries":[{"status","path","orig_path"?,"untracked","conflicted"}],"truncated"}}`；
/// 路径均为工作区相对路径，敏感路径条目不会返回；隐藏条目时 `truncated=true`。只读取，
/// 不修改 index、工作树或仓库配置。
///
/// 状态码：200 状态；401 未认证；403 缺少 `chat:read`；409 `not_a_git_repository`（工作区
/// 不是仓库顶层，含仅被外层仓库覆盖的情况）；413 `file_too_large`（git 输出超过字节上限）；
/// 500 I/O 失败；503 `git_unavailable`（本机没有 git 或 git 无法检查仓库）；
/// 504 `git_timeout`；503 `workspace_unavailable`（部署未配置工作区）。
pub(crate) async fn read_git_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    match workspace.git_status() {
        Ok(status) => success_json(StatusCode::OK, status),
        Err(error) => workspace_access_error(error),
    }
}

/// `GET <workspace_path>/git/diff`：只读返回工作区仓库的统一 diff。
///
/// 查询参数 `staged` 可选：`true` 返回已暂存差异（index 与 HEAD 之间），缺省或 `false`
/// 返回工作区相对 index 的未暂存差异；其他值 400。成功返回
/// `{"success":true,"data":{"staged","diff","bytes","limit"}}`，`diff` 为统一 diff 文本。
/// 命令禁用外部 diff、textconv、外部程序与颜色；输出超过 [`GIT_MAX_DIFF_BYTES`] 时返回
/// 413 而不是截断的不完整补丁。敏感路径通过引擎的 git pathspec 排除并由引擎后置校验；
/// 状态码与 `git/status` 相同，另加 400 `bad_request`。
pub(crate) async fn read_git_diff(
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
    let staged = match params.get("staged").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return invalid_workspace_query(),
    };
    match workspace.git_diff(staged) {
        Ok(diff) => success_json(StatusCode::OK, diff),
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

/// `POST <workspace_path>/file?path=`：原子创建新 UTF-8 文本文件，绝不覆盖既有目标。
///
/// 请求体是 JSON 对象 `{"content":"..."}`（`content` 可为空串以创建空文件）。只有拥有
/// `chat:write` 的已认证用户可创建。父目录必须已存在；成功 201 返回
/// `{"success":true,"data":{"path","content","bytes","limit"}}`，字段来自写入后重新读取的
/// 真实文件。目标已存在 409 `already_exists`；父目录不存在 404 `not_found`；非法/越界/
/// 链接/敏感路径 400 `invalid_workspace_path`；内容超过写入上限 413 `file_too_large`；
/// 内容含 NUL 415 `file_not_text`；请求体错误 400 `bad_request`；401/403/503 语义与其它
/// 写路由一致。并发创建同名文件只有一个请求成功，其余 409。
pub(crate) async fn create_workspace_file(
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
    match workspace.create_text_file(path, &payload.content) {
        Ok(file) => success_json(StatusCode::CREATED, file),
        Err(error) => workspace_access_error(error),
    }
}

/// `POST <workspace_path>/directory?path=`：创建单个新目录，绝不覆盖既有条目。
///
/// 只有拥有 `chat:write` 的已认证用户可创建；父目录必须已存在且位于工作区内。成功 201
/// 返回 `{"success":true,"data":{"name","path","type":"directory"}}`。已存在 409
/// `already_exists`；父目录不存在 404 `not_found`；非法/越界/链接/敏感路径 400
/// `invalid_workspace_path`；401/403/503 与其它写路由一致。不递归创建父目录。
pub(crate) async fn create_workspace_directory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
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
    match workspace.create_directory(path) {
        Ok(entry) => success_json(StatusCode::CREATED, entry),
        Err(error) => workspace_access_error(error),
    }
}

/// `POST <workspace_path>/rename`：在同一工作区内重命名/移动普通文件或目录。
///
/// 请求体只接受 `{"from":"...","to":"..."}`；两者都是工作区相对路径。需要 `chat:write`。
/// 不覆盖既有目标（409 `already_exists`），不移动符号链接/目录联接，源必须是普通文件或
/// 目录，目标父目录必须已存在，目录不能移入自身（400 `invalid_workspace_path`）；源不存在
/// 404 `not_found`。成功 200 返回 `{"success":true,"data":{"from","to","type"}}`。
pub(crate) async fn rename_workspace_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let payload: RenameWorkspaceEntryRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match workspace.rename_entry(&payload.from, &payload.to) {
        Ok(result) => success_json(StatusCode::OK, result),
        Err(error) => workspace_access_error(error),
    }
}

/// `POST <workspace_path>/delete`：永久删除一个普通文件或空目录。
///
/// 请求体只接受 `{"path":"..."}`；需要 `chat:write`。拒绝工作区根、敏感路径、符号链接/
/// 目录联接与其他条目类型（400 `invalid_workspace_path`）；非空目录 409 `not_empty`；
/// 目标不存在 404 `not_found`。成功 200 返回
/// `{"success":true,"data":{"path","type","deleted":true}}`。这是真实永久删除，不经过
/// 回收站或 checkpoint；调用方应在 UI 中要求显式确认。
pub(crate) async fn delete_workspace_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        return response;
    }
    let Some(workspace) = state.workspace().cloned() else {
        return workspace_unavailable();
    };
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let payload: DeleteWorkspaceEntryRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match workspace.delete_entry(&payload.path) {
        Ok(result) => success_json(StatusCode::OK, result),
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

/// 重命名请求体；`deny_unknown_fields` 拒绝额外字段。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameWorkspaceEntryRequest {
    /// 现有的工作区相对源路径。
    from: String,
    /// 尚不存在的工作区相对目标路径。
    to: String,
}

/// 删除请求体；`deny_unknown_fields` 拒绝额外字段。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteWorkspaceEntryRequest {
    /// 要删除的工作区相对路径。
    path: String,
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

/// 解析一个允许 0 的可选查询参数：缺省取 `default`，越界/非整数返回 `None`。
fn parse_bounded_nonnegative(raw: Option<&String>, default: usize, max: usize) -> Option<usize> {
    match raw {
        None => Some(default),
        Some(raw) => raw.parse::<usize>().ok().filter(|value| *value <= max),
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
        WorkspaceAccessError::AlreadyExists(_) => error_response(
            StatusCode::CONFLICT,
            ERROR_CODE_ALREADY_EXISTS,
            ERROR_MESSAGE_ALREADY_EXISTS,
        ),
        WorkspaceAccessError::NotEmpty(_) => error_response(
            StatusCode::CONFLICT,
            ERROR_CODE_NOT_EMPTY,
            ERROR_MESSAGE_NOT_EMPTY,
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
        WorkspaceAccessError::GitUnavailable(_) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_GIT_UNAVAILABLE,
            ERROR_MESSAGE_GIT_UNAVAILABLE,
        ),
        WorkspaceAccessError::NotARepository(_) => error_response(
            StatusCode::CONFLICT,
            ERROR_CODE_NOT_A_GIT_REPOSITORY,
            ERROR_MESSAGE_NOT_A_GIT_REPOSITORY,
        ),
        WorkspaceAccessError::GitTimeout(_) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            ERROR_CODE_GIT_TIMEOUT,
            ERROR_MESSAGE_GIT_TIMEOUT,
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
