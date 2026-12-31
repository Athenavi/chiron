//! 引擎内置的受限工作区工具：`list_files`、`read_file`、`search_files`、`write_file`
//! 与 `edit_file`。
//!
//! 桌面与 CLI 共用这一套实现，不复制工具代码。桌面工作区根由 [`prepare_workspace`]
//! 解析并创建：`CHIRON_WORKSPACE_ROOT` 优先，否则为 `<data_dir>/workspace`；CLI 用
//! [`Workspace::open_existing`] 校验用户显式提供的现有目录，不创建默认目录。
//! 所有路径参数都必须是相对路径，先由 `chiron-platform` 的
//! `safe_join` 做词法守卫（拒绝绝对路径、`..`、NUL、Windows 保留名等），再 canonicalize
//! 实际落点并确认仍在已规范化的工作区根内，因此符号链接/目录联接无法把访问带出根目录。
//! 工具输出与错误只包含工作区相对路径，不包含宿主机绝对路径。
//!
//! 内置代理工具不提供 shell、网络、删除或任意外部路径操作。`write_file` 与 `edit_file`
//! 在注册时标记为需要审批，由 engine 的运行时在调用前等待用户决定；`list_files`、
//! `read_file` 与 `search_files` 无需审批。工作台 HTTP API 另使用
//! [`Workspace::create_text_file`]、[`Workspace::create_directory`]、
//! [`Workspace::rename_entry`] 与 [`Workspace::delete_entry`] 提供受守卫的文件管理能力：
//! 这些方法不覆盖既有目标、不跟随符号链接/目录联接、拒绝敏感路径，并把所有错误限制为
//! 工作区相对路径；它们不会注册为模型工具。
//!
//! 除工具外，[`Workspace::list_entries`]、[`Workspace::read_text_file`]、
//! [`Workspace::write_text_file`] 与 [`Workspace::search_files`] 以带类别的
//! [`WorkspaceAccessError`] 暴露同一套受守卫的读写能力，供网关的 `/v1/workspace/*` 路由使用。
//! 所有路径先经过引擎共享的敏感路径 helper：`.git`、`.ssh` 等目录，`.env`/`.env.*`、
//! `id_rsa*`、`credentials*`、`secrets.*`、点文件凭据与私钥/密钥库扩展名一律拒绝读取、
//! 写入、编辑、创建、改名、删除或搜索；目录列举隐藏敏感项，遍历与搜索不会进入敏感目录，
//! Git 状态隐藏敏感条目，Git diff 在 pathspec 中排除敏感路径。它们与工具共享路径守卫、
//! 符号链接/目录联接拒绝、大小上限与“不返回宿主机绝对路径”的约束。搜索跳过二进制/
//! 非 UTF-8/超限文件。
//!
//! [`Workspace::git_status`] 与 [`Workspace::git_diff`] 只读地调用系统 `git` CLI：可执行文件
//! 名与子命令/参数固定，不经过 shell；仅以工作区根为 `-C` 目标，禁用可选锁、外部 diff、
//! textconv、fsmonitor 与全局/系统配置，要求仓库顶层就是工作区根，并施加超时与输出上限。
//! 本机没有 git、目标不是仓库或仓库根在工作区之外时返回明确错误，绝不返回假成功；
//! 不提供任何 Git 写操作。Git 输出不会包含敏感路径的名称（status）或内容（diff）。

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chiron_platform::PlatformError;
use chiron_platform::paths::{atomic_write, is_within, safe_join};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::approval::truncate_utf8_to;
use crate::{Tool, ToolDefinition, ToolError, ToolFuture, ToolRegistry};

/// 覆盖工作区根目录的环境变量名。
pub const WORKSPACE_ROOT_ENV: &str = "CHIRON_WORKSPACE_ROOT";
/// 未设置覆盖时，数据目录下的工作区目录名。
pub const WORKSPACE_DIR_NAME: &str = "workspace";
/// 只读目录列举工具名。
pub const LIST_FILES_TOOL: &str = "list_files";
/// 只读文本读取工具名。
pub const READ_FILE_TOOL: &str = "read_file";
/// 需要审批的文本写入工具名。
pub const WRITE_FILE_TOOL: &str = "write_file";
/// 只读名称/内容搜索工具名。
pub const SEARCH_FILES_TOOL: &str = "search_files";
/// 需要审批的唯一匹配文本编辑工具名。
pub const EDIT_FILE_TOOL: &str = "edit_file";

/// `read_file` 允许的最大文件字节数（512 KiB）。
pub const READ_FILE_MAX_BYTES: usize = 512 * 1024;
/// `write_file` 允许的最大内容字节数（256 KiB）。
pub const WRITE_FILE_MAX_BYTES: usize = 256 * 1024;
/// `edit_file` 允许读取和写回的最大文件/内容字节数（256 KiB）。
pub const EDIT_FILE_MAX_BYTES: usize = WRITE_FILE_MAX_BYTES;
/// `search_files` 默认最多返回的匹配数。
pub const SEARCH_DEFAULT_LIMIT: usize = 50;
/// `search_files` 允许的最大匹配数。
pub const SEARCH_MAX_LIMIT: usize = 200;
/// `search_files` 默认遍历深度（0 仅当前目录中的文件）。
pub const SEARCH_DEFAULT_DEPTH: usize = 8;
/// `search_files` 允许的最大遍历深度。
pub const SEARCH_MAX_DEPTH: usize = 16;
/// `search_files` JSON 结果的最大字节数（32 KiB）。
pub const SEARCH_MAX_RESULT_BYTES: usize = 32 * 1024;
/// `search_files` 单个文件的读取上限（与 `read_file` 相同，512 KiB）。
pub const SEARCH_MAX_FILE_BYTES: usize = READ_FILE_MAX_BYTES;
/// `search_files` 单次扫描的普通文件数量上限，避免超大目录无界遍历。
pub const SEARCH_MAX_FILES: usize = 5_000;
/// `search_files` 查询字符串的最大字节数。
pub const SEARCH_MAX_QUERY_BYTES: usize = 1024;
/// `search_files` 返回的每个匹配行文本上限（超出时截断并追加省略号）。
pub const SEARCH_MAX_LINE_BYTES: usize = 512;

/// 目录列举默认深度（1 表示只列直接子项）。
pub const LIST_DEFAULT_DEPTH: usize = 1;
/// 目录列举允许的最大深度。
pub const LIST_MAX_DEPTH: usize = 3;
/// 目录列举默认条目上限。
pub const LIST_DEFAULT_LIMIT: usize = 100;
/// 目录列举允许的最大条目数。
pub const LIST_MAX_LIMIT: usize = 500;
/// 目录列举 JSON 结果的最大字节数（32 KiB）。
pub const LIST_MAX_RESULT_BYTES: usize = 32 * 1024;
/// 工作台文件管理操作允许的最大相对路径段数（含文件名）。
pub const WORKSPACE_MUTATION_MAX_SEGMENTS: usize = 64;
/// 工作台文件管理操作允许的最大相对路径字节数。
pub const WORKSPACE_MUTATION_MAX_PATH_BYTES: usize = 4096;

/// 只读 Git 状态/差异命令的整体超时（含仓库根预检）。
pub const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// `git status --porcelain=v2` 原始输出字节上限（256 KiB）。
pub const GIT_MAX_STATUS_BYTES: usize = 256 * 1024;
/// Git 状态最多返回的变更条目数；超出时截断并标记 `truncated`。
pub const GIT_MAX_STATUS_ENTRIES: usize = 500;
/// `git diff` 输出的最大字节数（512 KiB）；超出返回 [`WorkspaceAccessError::TooLarge`]。
pub const GIT_MAX_DIFF_BYTES: usize = 512 * 1024;
/// Git 标准错误最多保留的字节数（只用于错误分类，不返回给调用方）。
const GIT_MAX_STDERR_BYTES: usize = 8 * 1024;
/// 仓库根预检输出的最大字节数。
const GIT_MAX_TOPLEVEL_BYTES: usize = 8 * 1024;

/// 所有工作区操作共享的敏感目录名（小写比较；名称末尾的点/空格先按 Windows 语义忽略）。
const SENSITIVE_DIRECTORIES: &[&str] = &[
    ".git", ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".svn", ".hg",
];
/// 所有工作区操作共享的敏感文件名（小写比较；名称末尾的点/空格先按 Windows 语义忽略）。
const SENSITIVE_FILE_NAMES: &[&str] = &[
    ".env",
    ".npmrc",
    ".netrc",
    ".pypirc",
    ".git-credentials",
    ".htpasswd",
    "secrets",
];
/// 所有工作区操作共享的敏感文件名前缀（小写比较）：`.env.*`、`id_rsa*`、`id_ed25519*`、
/// `credentials*`、`secrets.*` 等均在任意深度拒绝。
const SENSITIVE_FILE_PREFIXES: &[&str] = &[
    ".env.",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "credentials",
    "secrets.",
];
/// 所有工作区操作共享的敏感文件扩展名（小写比较）。
const SENSITIVE_FILE_EXTENSIONS: &[&str] =
    &["pem", "key", "p12", "pfx", "jks", "keystore", "kdbx", "ppk"];

/// 从 git 子进程环境中移除的变量：防止调用方环境把 Git 指向工作区之外、注入配置或
/// 触发外部程序/交互提示。
const GIT_ENV_REMOVE: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_PAGER",
    "PAGER",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_ATTR_NOSYSTEM",
    "GIT_OPTIONAL_LOCKS",
];

/// 工作区初始化失败原因；不包含工作区路径或文件内容。
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    /// 数据目录为空，无法派生默认工作区。
    #[error("data directory is empty")]
    EmptyDataDir,
    /// 显式提供的工作区目录不存在。
    #[error("workspace directory does not exist")]
    NotFound,
    /// 显式提供的工作区根不是绝对路径。
    #[error("workspace root must be an absolute path")]
    RelativeRoot,
    /// 解析后的工作区是文件系统根目录，不能作为工作区。
    #[error("workspace root must not be a filesystem root")]
    FilesystemRoot,
    /// 路径已存在但不是目录。
    #[error("workspace path exists but is not a directory")]
    NotADirectory,
    /// 创建工作区目录失败。
    #[error("cannot create workspace directory: {0}")]
    Create(io::Error),
    /// 规范化或确认工作区目录失败。
    #[error("cannot resolve workspace directory: {0}")]
    Resolve(io::Error),
}

/// 工作区访问失败类别（用户工作区 API 与内置工具共用）。
///
/// 每个变体的文案与工具错误保持一致，只包含工作区相对路径，不包含宿主机绝对路径或文件
/// 内容。调用方可以按变体映射状态码（如 400 / 404 / 413 / 415 / 500）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceAccessError {
    /// 路径为空、是绝对路径、包含 `..`/NUL/Windows 保留名，或经符号链接/目录联接逃出工作区。
    #[error("{0}")]
    InvalidPath(String),
    /// 请求参数（列举深度或条目上限）超出允许范围。
    #[error("{0}")]
    InvalidArgument(String),
    /// 目标不存在。
    #[error("{0}")]
    NotFound(String),
    /// 目标已存在，操作拒绝覆盖。
    #[error("{0}")]
    AlreadyExists(String),
    /// 目录非空，拒绝删除。
    #[error("{0}")]
    NotEmpty(String),
    /// 目标文件或列举结果超过大小上限。
    #[error("{0}")]
    TooLarge(String),
    /// 目标不是可读取的 UTF-8 普通文本文件（二进制、非 UTF-8 或非常规文件）。
    #[error("{0}")]
    NotText(String),
    /// 其他文件系统 I/O 失败。
    #[error("{0}")]
    Io(String),
    /// 本机没有可用的 git，或 git 无法检查该工作区仓库（不会返回假成功）。
    #[error("{0}")]
    GitUnavailable(String),
    /// 工作区根不是 git 仓库的顶层，或仓库根位于工作区之外。
    #[error("{0}")]
    NotARepository(String),
    /// 只读 git 子命令在超时时间内没有完成。
    #[error("{0}")]
    GitTimeout(String),
}

/// 工作区文件树条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceEntryKind {
    /// 普通文件。
    File,
    /// 目录。
    Directory,
    /// 符号链接或目录联接（列举时不会跟随，因此没有大小）。
    Symlink,
    /// 既非普通文件也非目录/符号链接的其他条目。
    Other,
}

/// 工作区目录中的一个条目；`path` 始终是工作区相对的 `/` 分隔路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceEntry {
    /// 条目名（单段文件名）。
    pub name: String,
    /// 相对工作区根目录的路径。
    pub path: String,
    /// 条目类型。
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
    /// 普通文件的字节数；目录、符号链接与其他条目为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// 工作区目录列举结果（与 `list_files` 工具的 JSON 形状一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceListing {
    /// 被列举目录的相对路径；根目录为 `"."`。
    pub path: String,
    /// 请求的深度。
    pub depth: usize,
    /// 请求的条目上限。
    pub limit: usize,
    /// 条目，按名称升序；深度大于 1 时先序展开。
    pub entries: Vec<WorkspaceEntry>,
    /// 是否因条目上限或结果字节上限而省略了条目。
    pub truncated: bool,
}

/// 读取到的工作区 UTF-8 文本文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceTextFile {
    /// 文件相对工作区根目录的路径。
    pub path: String,
    /// 文件原文。
    pub content: String,
    /// 内容字节数（即文件实际读取的字节数）。
    pub bytes: usize,
    /// 允许读取的最大字节数。
    pub limit: usize,
}

/// 工作区内重命名/移动的成功结果；两个路径都是工作区相对路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRename {
    /// 源路径。
    pub from: String,
    /// 目标路径。
    pub to: String,
    /// 被移动条目的类型（`file` 或 `directory`）。
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
}

/// 工作区内永久删除的成功结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceDeletion {
    /// 被删除条目的原路径（工作区相对路径）。
    pub path: String,
    /// 被删除条目的类型（`file` 或 `directory`）。
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
    /// 删除是否真实发生；成功响应恒为 `true`。
    pub deleted: bool,
}

/// 只读 Git 状态中的一个变更条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatusEntry {
    /// 两字符的 porcelain v2 状态（例如未暂存修改 `.M`、已暂存修改 `M.`、新增 `A.` 或未跟踪 `??`）。
    pub status: String,
    /// 工作区相对路径（`/` 分隔；仓库顶层等于工作区根）。
    pub path: String,
    /// 重命名/复制前的路径；当前实现使用 `--no-renames`，通常为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    /// 是否为未跟踪文件/目录。
    pub untracked: bool,
    /// 是否存在未合并冲突。
    pub conflicted: bool,
}

/// 只读 Git 状态（`git status --porcelain=v2 --branch`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatus {
    /// 当前分支名；分离 HEAD 或无法读取时为 `None`。
    pub branch: Option<String>,
    /// `HEAD` 指向的提交；尚未提交任何内容的初始仓库为 `None`。
    pub head: Option<String>,
    /// `HEAD` 是否处于分离状态。
    pub detached: bool,
    /// 没有任何可返回的变更（且未被截断或隐藏敏感条目）。
    pub clean: bool,
    /// 变更条目，按 git 输出顺序；路径均为工作区相对路径，敏感路径条目不会返回。
    pub entries: Vec<GitStatusEntry>,
    /// 是否因 [`GIT_MAX_STATUS_ENTRIES`] 截断条目，或因过滤敏感路径而隐藏了条目。
    pub truncated: bool,
}

/// 只读 Git 差异结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitDiff {
    /// 请求的是否为已暂存（index 与 HEAD 之间）的差异。
    pub staged: bool,
    /// 统一 diff 文本；路径为仓库相对路径（等于工作区相对路径），敏感路径已被排除。
    pub diff: String,
    /// diff 文本字节数。
    pub bytes: usize,
    /// [`GIT_MAX_DIFF_BYTES`]。
    pub limit: usize,
}

/// 搜索匹配类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMatchKind {
    /// 文件名包含查询字符串。
    Name,
    /// 文件某一行包含查询字符串。
    Content,
}

/// 一个工作区搜索匹配；路径始终是工作区相对的 `/` 分隔路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchMatch {
    /// 匹配类别：文件名或文件内容。
    pub kind: SearchMatchKind,
    /// 工作区相对路径。
    pub path: String,
    /// 内容匹配的 1 起始行号；文件名匹配为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// 内容匹配的（截断后的）行文本；文件名匹配为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// 工作区搜索工具的结果形状。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResults {
    /// 搜索的字面量查询。
    pub query: String,
    /// 搜索起始目录或文件的工作区相对路径；根目录为 `.`。
    pub path: String,
    /// 请求的遍历深度。
    pub depth: usize,
    /// 请求的匹配数上限。
    pub limit: usize,
    /// 是否区分大小写。
    pub case_sensitive: bool,
    /// 匹配列表，按先序扫描顺序；敏感路径不会出现。
    pub matches: Vec<SearchMatch>,
    /// 是否因匹配数、结果字节数、遍历深度或扫描文件数上限而截断。
    pub truncated: bool,
    /// 实际尝试扫描的普通文件数（不含被跳过的敏感路径）。
    pub files_scanned: usize,
}

/// 已创建并 canonicalize 的工作区根目录。
#[derive(Debug)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// 创建工作区目录（若不存在）并返回以真实路径为根的 [`Workspace`]。
    pub fn prepare(root: &Path) -> Result<Self, WorkspaceError> {
        if root.as_os_str().is_empty() {
            return Err(WorkspaceError::EmptyDataDir);
        }
        match fs::metadata(root) {
            Ok(metadata) if !metadata.is_dir() => return Err(WorkspaceError::NotADirectory),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(root).map_err(WorkspaceError::Create)?;
            }
            Err(error) => return Err(WorkspaceError::Create(error)),
        }
        let root = fs::canonicalize(root).map_err(WorkspaceError::Resolve)?;
        let metadata = fs::metadata(&root).map_err(WorkspaceError::Resolve)?;
        if !metadata.is_dir() {
            return Err(WorkspaceError::NotADirectory);
        }
        if root.parent().is_none() || root.file_name().is_none() {
            return Err(WorkspaceError::FilesystemRoot);
        }
        Ok(Self { root })
    }

    /// 校验一个已存在的目录并返回以真实路径为根的 [`Workspace`]。
    ///
    /// 不创建任何目录或文件。目录必须存在、可 canonicalize、确实是目录，且不能是文件系统
    /// 根目录；失败原因不含绝对路径或文件内容。CLI 的 `--workspace` 与任何需要复用现有
    /// 目录的调用方都应使用本方法，而不是会创建缺失目录的 [`Workspace::prepare`]。
    pub fn open_existing(root: &Path) -> Result<Self, WorkspaceError> {
        if root.as_os_str().is_empty() {
            return Err(WorkspaceError::EmptyDataDir);
        }
        match fs::metadata(root) {
            Ok(metadata) if !metadata.is_dir() => return Err(WorkspaceError::NotADirectory),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceError::NotFound);
            }
            Err(error) => return Err(WorkspaceError::Resolve(error)),
        }
        let root = fs::canonicalize(root).map_err(WorkspaceError::Resolve)?;
        let metadata = fs::metadata(&root).map_err(WorkspaceError::Resolve)?;
        if !metadata.is_dir() {
            return Err(WorkspaceError::NotADirectory);
        }
        if root.parent().is_none() || root.file_name().is_none() {
            return Err(WorkspaceError::FilesystemRoot);
        }
        Ok(Self { root })
    }

    /// 规范化后的工作区根目录（绝对路径）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn join(&self, rel: &str) -> Result<PathBuf, WorkspaceAccessError> {
        safe_join(&self.root, rel).map_err(path_access_error)
    }

    fn relative_components(&self, path: &Path) -> Vec<String> {
        path.strip_prefix(&self.root)
            .map(|relative| {
                relative
                    .components()
                    .filter_map(|component| match component {
                        Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn has_symlink_component(&self, path: &Path) -> io::Result<bool> {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        let mut current = self.root.clone();
        for component in relative.components() {
            if let Component::Normal(name) = component {
                current.push(name);
                if fs::symlink_metadata(&current)?.file_type().is_symlink() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// 列举 `rel` 下最多 `depth` 层、`limit` 个条目。
    ///
    /// `rel` 必须是工作区相对路径，根目录用 `"."`；`depth` 必须在
    /// `1..=LIST_MAX_DEPTH`，`limit` 必须在 `1..=LIST_MAX_LIMIT`。与 `list_files` 工具
    /// 共用同一套路径守卫、符号链接拒绝、敏感路径 helper 与结果大小上限；敏感条目被隐藏，
    /// 显式列举敏感目录返回 [`WorkspaceAccessError::InvalidPath`]。返回的路径均为工作区
    /// 相对路径，不包含宿主机绝对路径。
    pub fn list_entries(
        &self,
        rel: &str,
        depth: usize,
        limit: usize,
    ) -> Result<WorkspaceListing, WorkspaceAccessError> {
        if rel.is_empty() {
            return Err(WorkspaceAccessError::InvalidPath(
                empty_path_error().message,
            ));
        }
        if !(1..=LIST_MAX_DEPTH).contains(&depth) {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "depth must be between 1 and {LIST_MAX_DEPTH}"
            )));
        }
        if !(1..=LIST_MAX_LIMIT).contains(&limit) {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "limit must be between 1 and {LIST_MAX_LIMIT}"
            )));
        }
        let target = self.join(rel)?;
        let mut relative = self.relative_components(&target);
        reject_sensitive_path("list", rel, &relative)?;
        let canonical = fs::canonicalize(&target).map_err(|error| io_error("list", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("list", rel, "path"));
        }
        if self
            .has_symlink_component(&target)
            .map_err(|error| io_error("list", rel, &error))?
        {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot list '{rel}': refusing to follow a symbolic link or junction"
            )));
        }
        let metadata = fs::metadata(&canonical).map_err(|error| io_error("list", rel, &error))?;
        if !metadata.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot list '{rel}': not a directory"
            )));
        }
        let listed_path = display_relative(&relative);
        let mut entries = Vec::new();
        let mut truncated = false;
        collect_entries(
            &self.root,
            &canonical,
            &mut relative,
            depth,
            limit,
            &mut entries,
            &mut truncated,
        )?;
        let mut listing = WorkspaceListing {
            path: listed_path,
            depth,
            limit,
            entries,
            truncated,
        };
        loop {
            let encoded = serde_json::to_string(&listing).map_err(|error| {
                WorkspaceAccessError::Io(format!("failed to encode directory listing: {error}"))
            })?;
            if encoded.len() <= LIST_MAX_RESULT_BYTES {
                return Ok(listing);
            }
            if listing.entries.is_empty() {
                return Err(WorkspaceAccessError::TooLarge(
                    "directory listing is too large to return within the result size limit"
                        .to_owned(),
                ));
            }
            listing.entries.pop();
            listing.truncated = true;
        }
    }

    /// 读取工作区内的一个 UTF-8 文本文件。
    ///
    /// `rel` 必须是工作区相对路径。与 `read_file` 工具共用路径守卫、敏感路径 helper 与
    /// 符号链接/目录联接拒绝；大于 [`READ_FILE_MAX_BYTES`] 的文件返回
    /// [`WorkspaceAccessError::TooLarge`]，包含 NUL 字节或非 UTF-8 的文件返回
    /// [`WorkspaceAccessError::NotText`]。
    pub fn read_text_file(&self, rel: &str) -> Result<WorkspaceTextFile, WorkspaceAccessError> {
        if rel.is_empty() {
            return Err(WorkspaceAccessError::InvalidPath(
                empty_path_error().message,
            ));
        }
        let target = self.join(rel)?;
        let relative = self.relative_components(&target);
        reject_sensitive_path("read", rel, &relative)?;
        let canonical = fs::canonicalize(&target).map_err(|error| io_error("read", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("read", rel, "path"));
        }
        if self
            .has_symlink_component(&target)
            .map_err(|error| io_error("read", rel, &error))?
        {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot read '{rel}': refusing to follow a symbolic link or junction"
            )));
        }
        let metadata = fs::metadata(&canonical).map_err(|error| io_error("read", rel, &error))?;
        if !metadata.is_file() {
            return Err(WorkspaceAccessError::NotText(format!(
                "cannot read '{rel}': not a regular file"
            )));
        }
        if metadata.len() > READ_FILE_MAX_BYTES as u64 {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot read '{rel}': file is too large ({} bytes; limit is {READ_FILE_MAX_BYTES} bytes)",
                metadata.len()
            )));
        }
        let file = File::open(&canonical).map_err(|error| io_error("read", rel, &error))?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(READ_FILE_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error("read", rel, &error))?;
        if bytes.len() > READ_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot read '{rel}': file exceeds the {READ_FILE_MAX_BYTES}-byte limit"
            )));
        }
        if bytes.contains(&0) {
            return Err(WorkspaceAccessError::NotText(format!(
                "cannot read '{rel}': file appears to be binary (contains NUL bytes)"
            )));
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            WorkspaceAccessError::NotText(format!(
                "cannot read '{rel}': file is not valid UTF-8 text"
            ))
        })?;
        Ok(WorkspaceTextFile {
            path: display_relative(&relative),
            bytes: content.len(),
            limit: READ_FILE_MAX_BYTES,
            content,
        })
    }

    /// 原子替换工作区中一个已存在的 UTF-8 文本文件。
    ///
    /// 只接受已存在、可读且不超过 [`READ_FILE_MAX_BYTES`] 的普通文本文件；内容上限为
    /// [`WRITE_FILE_MAX_BYTES`]，包含 NUL 返回 [`WorkspaceAccessError::NotText`]。与所有
    /// 工作区操作共用敏感路径 helper，拒绝 `.git`、`.ssh`、`.env`、凭据、私钥与密钥库等
    /// 路径；拒绝工作区根、越界/非法路径与任何符号链接/目录联接组件。目标已存在，因此
    /// 不会创建文件或缺失的父目录。写入使用同目录临时文件、尽力 `fsync` 后 rename 覆盖，
    /// 成功返回写后重新读取的真实文件；错误只含工作区相对路径。
    pub fn write_text_file(
        &self,
        rel: &str,
        content: &str,
    ) -> Result<WorkspaceTextFile, WorkspaceAccessError> {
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
        let target = self.join(rel)?;
        if target == self.root {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot write '{rel}': path must name an existing file inside the workspace, not the workspace root"
            )));
        }
        reject_sensitive_path("write", rel, &self.relative_components(&target))?;
        self.ensure_no_link_components("write", rel, &target)?;
        // 复用公开读取守卫：必须已存在、是普通文本文件，并受大小与敏感路径检查约束。
        self.read_text_file(rel)?;
        atomic_write(&target, content.as_bytes())
            .map_err(|error| platform_error("write", rel, error))?;
        self.read_text_file(rel)
    }

    /// 在已存在的工作区目录内新建一个 UTF-8 文本文件，绝不覆盖既有条目。
    ///
    /// `rel` 必须是工作区相对路径，父目录必须已存在并真实位于工作区内。目标已存在返回
    /// [`WorkspaceAccessError::AlreadyExists`]，父目录不存在返回
    /// [`WorkspaceAccessError::NotFound`]。内容上限与 `write_file` 相同
    /// （[`WRITE_FILE_MAX_BYTES`]），包含 NUL 返回 [`WorkspaceAccessError::NotText`]。
    /// `..`、绝对/盘符/UNC 路径、NTFS 备用数据流、Windows 保留名、尾点/尾空格、控制或
    /// 不可移植字符、过深路径、符号链接/目录联接组件与敏感路径（`.git`、`.ssh`、`.env`、
    /// 私钥、凭据等）都会被拒绝；错误只含工作区相对路径。创建使用 `create_new`，并发创建
    /// 同名文件只有一个能成功。成功返回写入后重新读取的真实文件。
    pub fn create_text_file(
        &self,
        rel: &str,
        content: &str,
    ) -> Result<WorkspaceTextFile, WorkspaceAccessError> {
        if content.len() > WRITE_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot create '{rel}': content is too large ({} bytes; limit is {WRITE_FILE_MAX_BYTES} bytes)",
                content.len()
            )));
        }
        if content.contains('\0') {
            return Err(WorkspaceAccessError::NotText(format!(
                "cannot create '{rel}': content must not contain NUL bytes"
            )));
        }
        let final_target = self.prepare_new_entry("create", rel)?;
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&final_target)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(already_exists("create", rel));
            }
            Err(error) => return Err(mutation_io_error("create", rel, &error)),
        };
        let wrote = file.write_all(content.as_bytes());
        let _ = file.sync_all();
        drop(file);
        if let Err(error) = wrote {
            let _ = fs::remove_file(&final_target);
            return Err(mutation_io_error("create", rel, &error));
        }
        if let Err(error) = self.verify_mutation_target("create", rel, &final_target) {
            let _ = fs::remove_file(&final_target);
            return Err(error);
        }
        self.read_text_file(rel)
    }

    /// 新建一个空文件（等价于 `create_text_file(rel, "")`），绝不覆盖既有条目。
    pub fn create_empty_file(&self, rel: &str) -> Result<WorkspaceTextFile, WorkspaceAccessError> {
        self.create_text_file(rel, "")
    }

    /// 在已存在的工作区目录内新建一个目录，绝不覆盖既有条目。
    ///
    /// 路径与敏感路径守卫与 [`Workspace::create_text_file`] 相同；父目录必须已存在。
    /// 成功返回新建目录的工作区相对条目摘要。
    pub fn create_directory(&self, rel: &str) -> Result<WorkspaceEntry, WorkspaceAccessError> {
        let final_target = self.prepare_new_entry("create", rel)?;
        match fs::create_dir(&final_target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(already_exists("create", rel));
            }
            Err(error) => return Err(mutation_io_error("create", rel, &error)),
        }
        if let Err(error) = self.verify_mutation_target("create", rel, &final_target) {
            let _ = fs::remove_dir(&final_target);
            return Err(error);
        }
        Ok(WorkspaceEntry {
            name: final_target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: display_relative(&self.relative_components(&final_target)),
            kind: WorkspaceEntryKind::Directory,
            size: None,
        })
    }

    /// 在同一工作区内重命名/移动普通文件或目录，绝不覆盖既有目标。
    ///
    /// 源必须是真实存在的普通文件或目录（符号链接/目录联接被拒绝），目标父目录必须已存在
    /// 并位于工作区内，目标不得存在。目录不能被移动进自身；敏感路径、跨出工作区的路径与
    /// 路径中的任何符号链接/目录联接组件都会被拒绝。成功返回源、目标的工作区相对路径与
    /// 条目类型；错误只含工作区相对路径，不包含宿主机绝对路径或文件内容。
    pub fn rename_entry(
        &self,
        from: &str,
        to: &str,
    ) -> Result<WorkspaceRename, WorkspaceAccessError> {
        let source_target = self.mutation_target("rename", from)?;
        let dest_target = self.mutation_target("rename", to)?;
        let source_relative = self.relative_components(&source_target);
        let dest_relative = self.relative_components(&dest_target);
        reject_sensitive_path("rename", from, &source_relative)?;
        reject_sensitive_path("rename", to, &dest_relative)?;
        self.ensure_no_link_components("rename", from, &source_target)?;

        let source_canonical = match fs::canonicalize(&source_target) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceAccessError::NotFound(format!(
                    "cannot rename '{from}': not found"
                )));
            }
            Err(error) => return Err(mutation_io_error("rename", from, &error)),
        };
        if !is_within(&self.root, &source_canonical) {
            return Err(escape_error("rename", from, "source"));
        }
        let metadata = fs::symlink_metadata(&source_target)
            .map_err(|error| mutation_io_error("rename", from, &error))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot rename '{from}': refusing to move a symbolic link or junction"
            )));
        }
        let kind = if file_type.is_file() {
            WorkspaceEntryKind::File
        } else if file_type.is_dir() {
            WorkspaceEntryKind::Directory
        } else {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot rename '{from}': source is not a regular file or directory"
            )));
        };

        let dest_final = self.prepare_new_entry("rename", to)?;
        if kind == WorkspaceEntryKind::Directory && is_within(&source_canonical, &dest_final) {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot rename '{from}' to '{to}': a directory cannot be moved into itself"
            )));
        }
        fs::rename(&source_canonical, &dest_final)
            .map_err(|error| mutation_io_error("rename", from, &error))?;
        self.verify_mutation_target("rename", to, &dest_final)?;
        Ok(WorkspaceRename {
            from: display_relative(&source_relative),
            to: display_relative(&dest_relative),
            kind,
        })
    }

    /// 永久删除工作区内的一个普通文件或空目录。
    ///
    /// 仅接受真实存在的普通文件或空目录；符号链接/目录联接、非空目录、工作区根与敏感路径
    /// （`.git`、`.ssh`、`.env`、私钥、凭据等）返回错误且不触碰目标。此方法直接调用
    /// `remove_file` / `remove_dir`，是真实永久删除，**不经过**回收站或 checkpoint 数据
    /// 目录（[`Workspace`] 不持有数据目录引用，无法安全取得工作区外的 checkpoint 根）；
    /// 需要可撤销删除的调用方必须在 UI 中显式确认或自行先备份。错误只含工作区相对路径。
    pub fn delete_entry(&self, rel: &str) -> Result<WorkspaceDeletion, WorkspaceAccessError> {
        let target = self.mutation_target("delete", rel)?;
        let relative = self.relative_components(&target);
        reject_sensitive_path("delete", rel, &relative)?;
        self.ensure_no_link_components("delete", rel, &target)?;

        let source_canonical = match fs::canonicalize(&target) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceAccessError::NotFound(format!(
                    "cannot delete '{rel}': not found"
                )));
            }
            Err(error) => return Err(mutation_io_error("delete", rel, &error)),
        };
        if !is_within(&self.root, &source_canonical) {
            return Err(escape_error("delete", rel, "path"));
        }
        let metadata = fs::symlink_metadata(&target)
            .map_err(|error| mutation_io_error("delete", rel, &error))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot delete '{rel}': refusing to delete a symbolic link or junction"
            )));
        }
        let kind = if file_type.is_file() {
            WorkspaceEntryKind::File
        } else if file_type.is_dir() {
            WorkspaceEntryKind::Directory
        } else {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot delete '{rel}': target is not a regular file or directory"
            )));
        };

        if kind == WorkspaceEntryKind::File {
            fs::remove_file(&source_canonical)
                .map_err(|error| mutation_io_error("delete", rel, &error))?;
        } else {
            let mut entries = fs::read_dir(&source_canonical)
                .map_err(|error| mutation_io_error("delete", rel, &error))?;
            match entries.next() {
                Some(Ok(_)) => {
                    return Err(WorkspaceAccessError::NotEmpty(format!(
                        "cannot delete '{rel}': directory is not empty"
                    )));
                }
                Some(Err(error)) => return Err(mutation_io_error("delete", rel, &error)),
                None => {}
            }
            fs::remove_dir(&source_canonical)
                .map_err(|error| mutation_io_error("delete", rel, &error))?;
        }
        Ok(WorkspaceDeletion {
            path: display_relative(&relative),
            kind,
            deleted: true,
        })
    }

    /// 校验一个待新建/重命名目标的工作区相对路径，返回（目标父目录的规范化真实路径上的
    /// 最终目标，工作区相对段）。
    fn prepare_new_entry(&self, action: &str, rel: &str) -> Result<PathBuf, WorkspaceAccessError> {
        let target = self.mutation_target(action, rel)?;
        let relative = self.relative_components(&target);
        reject_sensitive_path(action, rel, &relative)?;
        self.ensure_no_link_components(action, rel, &target)?;
        let parent = target.parent().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path has no parent directory"
            ))
        })?;
        let canonical_parent = match fs::canonicalize(parent) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceAccessError::NotFound(format!(
                    "cannot {action} '{rel}': parent directory not found"
                )));
            }
            Err(error) => return Err(mutation_io_error(action, rel, &error)),
        };
        if !is_within(&self.root, &canonical_parent) {
            return Err(escape_error(action, rel, "parent directory"));
        }
        let metadata = fs::metadata(&canonical_parent)
            .map_err(|error| mutation_io_error(action, rel, &error))?;
        if !metadata.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': parent path is not a directory"
            )));
        }
        let name = target.file_name().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path has no file name"
            ))
        })?;
        let final_target = canonical_parent.join(name);
        match fs::symlink_metadata(&final_target) {
            Ok(_) => return Err(already_exists(action, rel)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(mutation_io_error(action, rel, &error)),
        }
        Ok(final_target)
    }

    /// 校验并返回工作区内的写操作目标；拒绝根目录、过深/过长路径、尾点/尾空格、
    /// 控制与不可移植字符。
    fn mutation_target(&self, action: &str, rel: &str) -> Result<PathBuf, WorkspaceAccessError> {
        if rel.len() > WORKSPACE_MUTATION_MAX_PATH_BYTES {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path is too long (limit is {WORKSPACE_MUTATION_MAX_PATH_BYTES} bytes)"
            )));
        }
        let target = self.join(rel)?;
        if target == self.root {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path must name an entry inside the workspace, not the workspace root"
            )));
        }
        let relative = target.strip_prefix(&self.root).map_err(|_| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path must stay inside the workspace"
            ))
        })?;
        let mut segments = 0usize;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(WorkspaceAccessError::InvalidPath(format!(
                    "cannot {action} '{rel}': path contains a component that is not allowed"
                )));
            };
            segments += 1;
            let Some(name) = name.to_str() else {
                return Err(WorkspaceAccessError::InvalidPath(format!(
                    "cannot {action} '{rel}': path must be valid UTF-8"
                )));
            };
            if name.ends_with('.') || name.ends_with(' ') {
                return Err(WorkspaceAccessError::InvalidPath(format!(
                    "cannot {action} '{rel}': names must not end with a dot or space"
                )));
            }
            if name.chars().any(|character| {
                character.is_control() || matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
            }) {
                return Err(WorkspaceAccessError::InvalidPath(format!(
                    "cannot {action} '{rel}': name contains characters that are not allowed"
                )));
            }
        }
        if segments == 0 {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path must name an entry inside the workspace"
            )));
        }
        if segments > WORKSPACE_MUTATION_MAX_SEGMENTS {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path is too deep (limit is {WORKSPACE_MUTATION_MAX_SEGMENTS} segments)"
            )));
        }
        Ok(target)
    }

    /// 拒绝路径中任何已存在的符号链接/目录联接组件（目标尚不存在的尾部会被跳过）。
    fn ensure_no_link_components(
        &self,
        action: &str,
        rel: &str,
        target: &Path,
    ) -> Result<(), WorkspaceAccessError> {
        let relative = target.strip_prefix(&self.root).map_err(|_| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot {action} '{rel}': path must stay inside the workspace"
            ))
        })?;
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(WorkspaceAccessError::InvalidPath(format!(
                    "cannot {action} '{rel}': path contains a component that is not allowed"
                )));
            };
            current.push(name);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(WorkspaceAccessError::InvalidPath(format!(
                        "cannot {action} '{rel}': refusing to follow or replace a symbolic link or junction"
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(mutation_io_error(action, rel, &error)),
            }
        }
        Ok(())
    }

    /// 规范化已完成写入/重命名的真实目标，并确认它仍在工作区根内。
    fn verify_mutation_target(
        &self,
        action: &str,
        rel: &str,
        target: &Path,
    ) -> Result<(), WorkspaceAccessError> {
        let canonical =
            fs::canonicalize(target).map_err(|error| mutation_io_error(action, rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error(action, rel, "path"));
        }
        Ok(())
    }

    /// 在 `rel` 下按字面量子串搜索文件名与 UTF-8 文本内容。
    ///
    /// 只遍历工作区内的真实普通文件与目录；符号链接/目录联接不会被跟随。二进制、非 UTF-8、
    /// 超过 [`SEARCH_MAX_FILE_BYTES`] 或读取失败的文件会被跳过。返回数量受 `limit`、结果
    /// 字节数受 [`SEARCH_MAX_RESULT_BYTES`]、遍历深度受 `depth`、扫描文件数受
    /// [`SEARCH_MAX_FILES`] 限制；结果中只有工作区相对路径，不包含宿主机绝对路径。
    ///
    /// `rel` 必须是工作区相对路径（根目录用 `"."`）。敏感目录（`.git`、`.ssh`、`.gnupg`
    /// 等）与敏感文件（`.env`、`.env.*`、私钥、证书/密钥库、凭据文件）会被完整跳过：既不
    /// 返回文件名匹配，也不读取内容；显式把 `rel` 指向敏感路径返回 [`WorkspaceAccessError::InvalidPath`]。
    /// `depth` 在 `0..=SEARCH_MAX_DEPTH`，`limit` 在 `1..=SEARCH_MAX_LIMIT`，查询不能为空、
    /// 不能包含 NUL/换行且不超过 [`SEARCH_MAX_QUERY_BYTES`]。
    pub fn search_files(
        &self,
        rel: &str,
        query: &str,
        case_sensitive: bool,
        depth: usize,
        limit: usize,
    ) -> Result<SearchResults, WorkspaceAccessError> {
        if rel.is_empty() {
            return Err(WorkspaceAccessError::InvalidPath(
                empty_path_error().message,
            ));
        }
        if query.is_empty() {
            return Err(WorkspaceAccessError::InvalidArgument(
                "query must not be empty".to_owned(),
            ));
        }
        if query.len() > SEARCH_MAX_QUERY_BYTES {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "query is too long ({} bytes; limit is {SEARCH_MAX_QUERY_BYTES} bytes)",
                query.len()
            )));
        }
        if query.contains(['\0', '\n', '\r']) {
            return Err(WorkspaceAccessError::InvalidArgument(
                "query must not contain NUL bytes or line breaks".to_owned(),
            ));
        }
        if depth > SEARCH_MAX_DEPTH {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "depth must be between 0 and {SEARCH_MAX_DEPTH}"
            )));
        }
        if !(1..=SEARCH_MAX_LIMIT).contains(&limit) {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "limit must be between 1 and {SEARCH_MAX_LIMIT}"
            )));
        }

        let target = self.join(rel)?;
        let relative = self.relative_components(&target);
        reject_sensitive_path("search", rel, &relative)?;
        let search_path = display_relative(&relative);
        let canonical =
            fs::canonicalize(&target).map_err(|error| io_error("search", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("search", rel, "path"));
        }
        if self
            .has_symlink_component(&target)
            .map_err(|error| io_error("search", rel, &error))?
        {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot search '{rel}': refusing to follow a symbolic link or junction"
            )));
        }
        let metadata = fs::metadata(&canonical).map_err(|error| io_error("search", rel, &error))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot search '{rel}': target is not a regular file or directory"
            )));
        }
        let needle = if case_sensitive {
            None
        } else {
            Some(query.to_lowercase())
        };
        let mut state = SearchState {
            root: &self.root,
            query,
            needle: needle.as_deref().unwrap_or(query),
            case_sensitive,
            limit,
            matches: Vec::new(),
            truncated: false,
            files_scanned: 0,
        };
        let mut current_relative = relative;
        if metadata.is_file() {
            state.search_file(&canonical, &mut current_relative);
        } else {
            state.walk_dir(&canonical, &mut current_relative, depth)?;
        }

        let mut results = SearchResults {
            query: query.to_owned(),
            path: search_path,
            depth,
            limit,
            case_sensitive,
            matches: state.matches,
            truncated: state.truncated,
            files_scanned: state.files_scanned,
        };
        loop {
            let encoded = serde_json::to_string(&results).map_err(|error| {
                WorkspaceAccessError::Io(format!("failed to encode search results: {error}"))
            })?;
            if encoded.len() <= SEARCH_MAX_RESULT_BYTES {
                return Ok(results);
            }
            if results.matches.is_empty() {
                return Err(WorkspaceAccessError::TooLarge(
                    "search results are too large to return within the result size limit"
                        .to_owned(),
                ));
            }
            results.matches.pop();
            results.truncated = true;
        }
    }

    /// 只读查询工作区仓库的 Git 状态。
    ///
    /// 要求工作区根本身是 Git 仓库的顶层：不会向上发现工作区外的仓库，也不会接受
    /// `core.worktree` 指向其他目录的布局。命令固定为
    /// `git status --porcelain=v2 --branch -z --untracked-files=normal --ignored=no --no-renames --ignore-submodules=all`，
    /// 不经过 shell，不使用外部 diff/textconv/fsmonitor。输出超过 [`GIT_MAX_STATUS_BYTES`]
    /// 返回 [`WorkspaceAccessError::TooLarge`]；条目超过 [`GIT_MAX_STATUS_ENTRIES`] 时截断并
    /// 标记 `truncated`；敏感路径条目被隐藏，同样标记 `truncated`（`clean` 为 `false`），
    /// 避免泄露路径名或把仓库误报为干净。本机没有 git 返回
    /// [`WorkspaceAccessError::GitUnavailable`]，工作区不是仓库顶层返回
    /// [`WorkspaceAccessError::NotARepository`]，超时返回 [`WorkspaceAccessError::GitTimeout`]。
    pub fn git_status(&self) -> Result<GitStatus, WorkspaceAccessError> {
        let deadline = Instant::now() + GIT_COMMAND_TIMEOUT;
        self.ensure_git_repository(deadline)?;
        let output = run_git(
            self.root(),
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--untracked-files=normal",
                "--ignored=no",
                "--no-renames",
                "--ignore-submodules=all",
            ],
            GIT_MAX_STATUS_BYTES,
            deadline,
        )?;
        if !output.success {
            return Err(git_failure("status", &output.stderr));
        }
        parse_git_status(&output.stdout)
    }

    /// 只读查询工作区仓库的差异。
    ///
    /// `staged` 为 `true` 时返回已暂存差异（`--cached`），否则返回工作区相对 index 的未暂存
    /// 差异。固定使用 `--no-ext-diff --no-textconv --no-color --no-renames
    /// --ignore-submodules=all`，不经过 shell，不执行仓库配置或 `.gitattributes` 指定的外部
    /// 程序。与共享敏感路径 helper 相同的目录、文件名、前缀与扩展名通过大小写不敏感的 git
    /// pathspec 排除，因此 diff 不会包含 `.git`、`.env`、私钥、凭据或密钥库内容；输出前再
    /// 检查 diff 文件头，若仍出现敏感组件则拒绝整份结果（不回传内容）。输出超过
    /// [`GIT_MAX_DIFF_BYTES`] 返回 [`WorkspaceAccessError::TooLarge`]，不会截断成误导性的
    /// 不完整补丁。错误语义与 [`Workspace::git_status`] 相同。
    pub fn git_diff(&self, staged: bool) -> Result<GitDiff, WorkspaceAccessError> {
        let deadline = Instant::now() + GIT_COMMAND_TIMEOUT;
        self.ensure_git_repository(deadline)?;
        let mut args = vec![
            "diff".to_owned(),
            "--no-ext-diff".to_owned(),
            "--no-textconv".to_owned(),
            "--no-color".to_owned(),
            "--no-renames".to_owned(),
            "--ignore-submodules=all".to_owned(),
        ];
        if staged {
            args.push("--cached".to_owned());
        }
        args.push("--".to_owned());
        args.extend(git_sensitive_exclude_pathspecs());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run_git(self.root(), &arg_refs, GIT_MAX_DIFF_BYTES, deadline)?;
        if !output.success {
            return Err(git_failure("diff", &output.stderr));
        }
        let diff = String::from_utf8(output.stdout).map_err(|_| {
            WorkspaceAccessError::Io("git diff output is not valid UTF-8".to_owned())
        })?;
        if diff
            .lines()
            .filter(|line| line.starts_with("diff --git "))
            .any(git_diff_header_has_sensitive_path)
        {
            return Err(WorkspaceAccessError::InvalidPath(
                "git diff output contains a sensitive path".to_owned(),
            ));
        }
        Ok(GitDiff {
            staged,
            bytes: diff.len(),
            limit: GIT_MAX_DIFF_BYTES,
            diff,
        })
    }

    /// 确认 git 可用，且工作区根就是仓库顶层；绝不接受工作区之外或包含工作区的外层仓库。
    fn ensure_git_repository(&self, deadline: Instant) -> Result<(), WorkspaceAccessError> {
        let output = run_git(
            self.root(),
            &["rev-parse", "--show-toplevel"],
            GIT_MAX_TOPLEVEL_BYTES,
            deadline,
        )?;
        if !output.success {
            return Err(if not_a_repository(&output.stderr) {
                WorkspaceAccessError::NotARepository("workspace is not a git repository".to_owned())
            } else {
                WorkspaceAccessError::GitUnavailable(
                    "git cannot inspect the workspace repository".to_owned(),
                )
            });
        }
        let reported = String::from_utf8_lossy(&output.stdout);
        let reported = reported.trim();
        if reported.is_empty() {
            return Err(WorkspaceAccessError::NotARepository(
                "workspace is not a git repository".to_owned(),
            ));
        }
        let outside = || {
            WorkspaceAccessError::NotARepository(
                "the git repository root must equal the workspace root".to_owned(),
            )
        };
        let canonical = fs::canonicalize(reported).map_err(|_| outside())?;
        if canonical != self.root() {
            return Err(outside());
        }
        Ok(())
    }

    /// 在现有 UTF-8 文件内做唯一字面量替换，并原子写回。
    ///
    /// 不创建目录、不覆盖符号链接/目录联接；仅纯换行（所有换行均为 CRLF）时按 CRLF 写回，
    /// 否则统一为 LF。UTF-8 BOM 作为内容原样保留。匹配按换行归一化后的文本进行，因此 LF 的
    /// 参数可编辑 CRLF 文件而不改变其换行风格。
    fn edit(
        &self,
        rel: &str,
        old_text: &str,
        new_text: &str,
    ) -> Result<String, WorkspaceAccessError> {
        if rel.is_empty() {
            return Err(WorkspaceAccessError::InvalidPath(
                empty_path_error().message,
            ));
        }
        if old_text.is_empty() {
            return Err(WorkspaceAccessError::InvalidArgument(
                "old_text must not be empty".to_owned(),
            ));
        }
        if old_text.len() > EDIT_FILE_MAX_BYTES || new_text.len() > EDIT_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot edit '{rel}': old_text and new_text must each be at most {EDIT_FILE_MAX_BYTES} bytes"
            )));
        }

        let target = self.join(rel)?;
        if target == self.root {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot edit '{rel}': path must name a file inside the workspace, not the workspace root"
            )));
        }
        reject_sensitive_path("edit", rel, &self.relative_components(&target))?;
        let parent = target.parent().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot edit '{rel}': path has no parent directory"
            ))
        })?;
        let canonical_parent =
            fs::canonicalize(parent).map_err(|error| io_error("edit", rel, &error))?;
        if !is_within(&self.root, &canonical_parent) {
            return Err(escape_error("edit", rel, "parent directory"));
        }
        let file_name = target.file_name().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!("cannot edit '{rel}': path has no file name"))
        })?;
        let final_target = canonical_parent.join(file_name);
        let metadata = match fs::symlink_metadata(&final_target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceAccessError::NotFound(format!(
                    "cannot edit '{rel}': not found"
                )));
            }
            Err(error) => return Err(io_error("edit", rel, &error)),
        };
        if metadata.file_type().is_symlink() {
            if fs::canonicalize(&final_target).is_ok_and(|target| !is_within(&self.root, &target)) {
                return Err(escape_error("edit", rel, "path"));
            }
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot edit '{rel}': refusing to edit a symbolic link or junction"
            )));
        }
        if !metadata.is_file() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot edit '{rel}': not a regular file"
            )));
        }
        let canonical_target =
            fs::canonicalize(&final_target).map_err(|error| io_error("edit", rel, &error))?;
        if !is_within(&self.root, &canonical_target) {
            return Err(escape_error("edit", rel, "path"));
        }
        if self
            .has_symlink_component(&target)
            .map_err(|error| io_error("edit", rel, &error))?
        {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot edit '{rel}': refusing to edit through a symbolic link or junction"
            )));
        }
        if metadata.len() > EDIT_FILE_MAX_BYTES as u64 {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot edit '{rel}': file is too large ({} bytes; limit is {EDIT_FILE_MAX_BYTES} bytes)",
                metadata.len()
            )));
        }

        let file = File::open(&final_target).map_err(|error| io_error("edit", rel, &error))?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(EDIT_FILE_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error("edit", rel, &error))?;
        if bytes.len() > EDIT_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot edit '{rel}': file exceeds the {EDIT_FILE_MAX_BYTES}-byte limit"
            )));
        }
        if bytes.contains(&0) {
            return Err(WorkspaceAccessError::NotText(format!(
                "cannot edit '{rel}': file appears to be binary (contains NUL bytes)"
            )));
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            WorkspaceAccessError::NotText(format!(
                "cannot edit '{rel}': file is not valid UTF-8 text"
            ))
        })?;

        let newline = detect_line_ending(&content);
        let normalized = normalize_newlines(&content);
        let old_normalized = normalize_newlines(old_text);
        let new_normalized = normalize_newlines(new_text);
        let matches = normalized.match_indices(&old_normalized).count();
        if matches == 0 {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "cannot edit '{rel}': old_text was not found"
            )));
        }
        if matches > 1 {
            return Err(WorkspaceAccessError::InvalidArgument(format!(
                "cannot edit '{rel}': old_text matched {matches} times; provide a unique match"
            )));
        }
        let offset = normalized
            .find(&old_normalized)
            .expect("one match was counted");
        let line = normalized[..offset]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let replaced = normalized.replacen(&old_normalized, &new_normalized, 1);
        let output = match newline {
            "crlf" => replaced.replace('\n', "\r\n"),
            _ => replaced,
        };
        if output.len() > EDIT_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot edit '{rel}': resulting content is too large ({} bytes; limit is {EDIT_FILE_MAX_BYTES} bytes)",
                output.len()
            )));
        }
        atomic_write(&final_target, output.as_bytes())
            .map_err(|error| platform_error("edit", rel, error))?;
        Ok(json!({
            "path": display_relative(&self.relative_components(&target)),
            "bytes": output.len(),
            "replacements": 1,
            "line": line,
            "newline": newline,
        })
        .to_string())
    }

    fn write(&self, rel: &str, content: &str) -> Result<String, WorkspaceAccessError> {
        if content.len() > WRITE_FILE_MAX_BYTES {
            return Err(WorkspaceAccessError::TooLarge(format!(
                "cannot write '{rel}': content is too large ({} bytes; limit is {WRITE_FILE_MAX_BYTES} bytes)",
                content.len()
            )));
        }
        let target = self.join(rel)?;
        if target == self.root {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot write '{rel}': path must name a file inside the workspace, not the workspace root"
            )));
        }
        reject_sensitive_path("write", rel, &self.relative_components(&target))?;
        let parent = target.parent().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot write '{rel}': path has no parent directory"
            ))
        })?;
        let canonical_parent = self.ensure_parent_directories(parent, rel)?;
        let file_name = target.file_name().ok_or_else(|| {
            WorkspaceAccessError::InvalidPath(format!(
                "cannot write '{rel}': path has no file name"
            ))
        })?;
        let final_target = canonical_parent.join(file_name);
        if !is_within(&self.root, &final_target) {
            return Err(escape_error("write", rel, "path"));
        }
        let existed = match fs::symlink_metadata(&final_target) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_symlink() {
                    if fs::canonicalize(&final_target)
                        .is_ok_and(|target| !is_within(&self.root, &target))
                    {
                        return Err(escape_error("write", rel, "path"));
                    }
                    return Err(WorkspaceAccessError::InvalidPath(format!(
                        "cannot write '{rel}': refusing to overwrite a symbolic link or junction"
                    )));
                }
                if file_type.is_dir() {
                    return Err(WorkspaceAccessError::InvalidPath(format!(
                        "cannot write '{rel}': target is a directory"
                    )));
                }
                if !file_type.is_file() {
                    return Err(WorkspaceAccessError::InvalidPath(format!(
                        "cannot write '{rel}': target is not a regular file"
                    )));
                }
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error("write", rel, &error)),
        };
        atomic_write(&final_target, content.as_bytes())
            .map_err(|error| platform_error("write", rel, error))?;
        Ok(json!({
            "path": display_relative(&self.relative_components(&target)),
            "bytes": content.len(),
            "replaced": existed,
        })
        .to_string())
    }

    /// 校验父目录中已存在的最近祖先仍在工作区内，创建缺失目录，并在创建后再次校验。
    fn ensure_parent_directories(
        &self,
        parent: &Path,
        rel: &str,
    ) -> Result<PathBuf, WorkspaceAccessError> {
        let mut existing = parent;
        loop {
            match fs::canonicalize(existing) {
                Ok(canonical) => {
                    if !is_within(&self.root, &canonical) {
                        return Err(escape_error("write", rel, "parent directory"));
                    }
                    if !canonical.is_dir() {
                        return Err(WorkspaceAccessError::InvalidPath(format!(
                            "cannot write '{rel}': parent path is not a directory"
                        )));
                    }
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some(up) = existing.parent() else {
                        return Err(io_error("write", rel, &error));
                    };
                    existing = up;
                }
                Err(error) => return Err(io_error("write", rel, &error)),
            }
        }
        fs::create_dir_all(parent).map_err(|error| io_error("write", rel, &error))?;
        let canonical = fs::canonicalize(parent).map_err(|error| io_error("write", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("write", rel, "parent directory"));
        }
        if !canonical.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot write '{rel}': parent path is not a directory"
            )));
        }
        Ok(canonical)
    }
}

/// 敏感名称比较前的小写化：忽略大小写，并按 Windows 文件系统语义忽略末尾的点/空格。
fn normalize_sensitive_component(name: &str) -> String {
    name.trim_end_matches(|character| matches!(character, ' ' | '.'))
        .to_ascii_lowercase()
}

/// 判断名称是否为敏感目录（目录段在任意深度都生效）。
fn is_sensitive_directory_name(name: &str) -> bool {
    let lower = normalize_sensitive_component(name);
    SENSITIVE_DIRECTORIES.contains(&lower.as_str())
}

/// 判断名称是否为敏感文件：精确名称、前缀（`.env.*`、`id_rsa*`、`credentials*`、
/// `secrets.*` 等）或敏感扩展名，大小写不敏感。
fn is_sensitive_file_name(name: &str) -> bool {
    let lower = normalize_sensitive_component(name);
    if SENSITIVE_FILE_NAMES.contains(&lower.as_str()) {
        return true;
    }
    if SENSITIVE_FILE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(*prefix))
    {
        return true;
    }
    matches!(
        lower.rsplit_once('.'),
        Some((_, extension)) if SENSITIVE_FILE_EXTENSIONS.contains(&extension)
    )
}

/// 单个路径组件是否敏感：既按敏感目录名判断，也按敏感文件名判断，因此任意祖先组件为
/// `.git`、`.ssh`、`secrets.json` 等时都会命中。
fn is_sensitive_component(name: &str) -> bool {
    is_sensitive_directory_name(name) || is_sensitive_file_name(name)
}

/// 相对路径（组件列表）是否包含任何敏感组件。
fn is_sensitive_path(relative: &[String]) -> bool {
    relative.iter().any(|name| is_sensitive_component(name))
}

/// Git 输出中的 `/` 或 `\` 分隔相对路径是否包含敏感组件。
fn is_sensitive_git_path(path: &str) -> bool {
    path.split(['/', '\\']).any(is_sensitive_component)
}

/// 防御性检查 Git diff 文件头：按空白、斜杠、反斜杠与引号切分后，任何片段命中共享敏感
/// 规则都视为不安全（覆盖带尾点/尾空格的路径变体）。只检查 `diff --git ` 头，不扫描普通
/// 补丁行，避免把普通文件内容误判成路径。
fn git_diff_header_has_sensitive_path(line: &str) -> bool {
    line.split([' ', '\t', '/', '\\', '"'])
        .filter(|part| !part.is_empty())
        .any(is_sensitive_component)
}

/// 与读写/列举/搜索一致的 git pathspec 排除列表。`icase` + `glob` 让大小写不敏感的前缀/
/// 扩展名在任意深度生效；`**` 匹配工作区根与任意子目录，根目录的 `.env` 也不会漏掉。
fn git_sensitive_exclude_pathspecs() -> Vec<String> {
    let exclude = |pattern: &str| format!(":(exclude,icase,glob){pattern}");
    let mut pathspecs = Vec::new();
    for name in SENSITIVE_DIRECTORIES {
        pathspecs.push(exclude(&format!("**/{name}")));
        pathspecs.push(exclude(&format!("**/{name}/**")));
    }
    for name in SENSITIVE_FILE_NAMES {
        pathspecs.push(exclude(&format!("**/{name}")));
    }
    for prefix in SENSITIVE_FILE_PREFIXES {
        pathspecs.push(exclude(&format!("**/{prefix}*")));
    }
    for extension in SENSITIVE_FILE_EXTENSIONS {
        pathspecs.push(exclude(&format!("**/*.{extension}")));
    }
    pathspecs
}

/// 所有工作区操作拒绝敏感路径：任一组件命中敏感目录/文件名都返回稳定的
/// [`WorkspaceAccessError::InvalidPath`]；错误文案只含工作区相对路径，不含宿主路径或内容。
fn reject_sensitive_path(
    action: &str,
    rel: &str,
    relative: &[String],
) -> Result<(), WorkspaceAccessError> {
    if is_sensitive_path(relative) {
        Err(WorkspaceAccessError::InvalidPath(format!(
            "cannot {action} '{rel}': sensitive paths are not allowed"
        )))
    } else {
        Ok(())
    }
}

/// 固定文案的“目标已存在”错误：不包含宿主机路径。
fn already_exists(action: &str, rel: &str) -> WorkspaceAccessError {
    WorkspaceAccessError::AlreadyExists(format!("cannot {action} '{rel}': already exists"))
}

/// 写操作的 I/O 错误分类：只返回固定原因，不回显操作系统错误文案（可能含绝对路径）。
fn mutation_io_error(action: &str, rel: &str, error: &io::Error) -> WorkspaceAccessError {
    let message = format!(
        "cannot {action} '{rel}': {}",
        match error.kind() {
            io::ErrorKind::NotFound => "not found",
            io::ErrorKind::PermissionDenied => "permission denied",
            io::ErrorKind::AlreadyExists => "already exists",
            io::ErrorKind::InvalidInput => "invalid path",
            io::ErrorKind::DirectoryNotEmpty => "directory is not empty",
            _ => "the filesystem rejected the operation",
        }
    );
    match error.kind() {
        io::ErrorKind::NotFound => WorkspaceAccessError::NotFound(message),
        io::ErrorKind::AlreadyExists => WorkspaceAccessError::AlreadyExists(message),
        io::ErrorKind::DirectoryNotEmpty => WorkspaceAccessError::NotEmpty(message),
        _ => WorkspaceAccessError::Io(message),
    }
}

/// 只读 git 子命令的原始输出（不直接返回给调用方）。
struct GitOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn git_timeout() -> WorkspaceAccessError {
    WorkspaceAccessError::GitTimeout(format!(
        "git command did not finish within {} seconds",
        GIT_COMMAND_TIMEOUT.as_secs()
    ))
}

fn not_a_repository(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("not a git repository")
}

/// 把预检通过后的 git 失败归类：绝不把 stderr（可能含宿主机路径）返回给调用方。
fn git_failure(action: &str, stderr: &[u8]) -> WorkspaceAccessError {
    if not_a_repository(stderr) {
        WorkspaceAccessError::NotARepository("workspace is not a git repository".to_owned())
    } else {
        WorkspaceAccessError::Io(format!("git {action} failed"))
    }
}

/// 运行固定参数的只读 git 子命令：不经过 shell，stdin 关闭，stdout/stderr 由线程限长读取，
/// 整体受 `deadline` 约束；超时会终止子进程并等待其退出。
fn run_git(
    root: &Path,
    args: &[&str],
    max_stdout: usize,
    deadline: Instant,
) -> Result<GitOutput, WorkspaceAccessError> {
    if Instant::now() >= deadline {
        return Err(git_timeout());
    }
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(git_compatible_path(root))
        .arg("-c")
        .arg("core.fsmonitor=false")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in GIT_ENV_REMOVE {
        command.env_remove(key);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C");
    // 只允许从工作区根开始向上发现仓库：工作区父目录作为 ceiling；返回的顶层随后仍会与
    // 工作区根做 canonicalize 比较，外层仓库不会被当作工作区仓库。
    if let Some(parent) = root.parent() {
        command.env("GIT_CEILING_DIRECTORIES", git_compatible_path(parent));
    }
    let mut child = command.spawn().map_err(|error| {
        let reason = if error.kind() == io::ErrorKind::NotFound {
            "the git executable was not found"
        } else {
            "the git executable could not be started"
        };
        WorkspaceAccessError::GitUnavailable(format!("git is unavailable: {reason}"))
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| WorkspaceAccessError::Io("cannot capture git output".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| WorkspaceAccessError::Io("cannot capture git output".to_owned()))?;
    let stdout_handle = thread::spawn(move || read_git_pipe(stdout, max_stdout));
    let stderr_handle = thread::spawn(move || read_git_pipe(stderr, GIT_MAX_STDERR_BYTES));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let (stdout, stdout_exceeded) = stdout_handle.join().unwrap_or((Vec::new(), false));
    let (stderr, _) = stderr_handle.join().unwrap_or((Vec::new(), false));
    if timed_out {
        return Err(git_timeout());
    }
    if stdout_exceeded {
        return Err(WorkspaceAccessError::TooLarge(format!(
            "git output exceeds the {max_stdout}-byte limit"
        )));
    }
    let Some(status) = status else {
        return Err(WorkspaceAccessError::Io(
            "git command did not return an exit status".to_owned(),
        ));
    };
    Ok(GitOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

/// 最多读取 `limit` 字节；超出时丢弃剩余输出并返回 `exceeded = true`（读端关闭后子进程会
/// 收到 broken pipe 并退出，不会无限阻塞）。
fn read_git_pipe<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return (data, false),
            Ok(count) => {
                let remaining = limit.saturating_sub(data.len());
                if count > remaining {
                    data.extend_from_slice(&buffer[..remaining]);
                    return (data, true);
                }
                data.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return (data, false),
        }
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// 把 canonicalize 得到的 Windows `\\?\` 前缀路径还原成 git 可接受的普通路径。
fn git_compatible_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// 解析一条 porcelain v2 的已跟踪/未合并条目；`rest` 已去掉记录类型与类型后的空格。
fn status_entry(rest: &str, renamed: bool, conflicted: bool) -> Option<GitStatusEntry> {
    let field_count = if renamed {
        9
    } else if conflicted {
        10
    } else {
        8
    };
    let mut fields = rest.splitn(field_count, ' ');
    let status = fields.next()?.to_owned();
    if status.len() != 2 {
        return None;
    }
    let path = fields.last()?.to_owned();
    if path.is_empty() {
        return None;
    }
    Some(GitStatusEntry {
        status,
        path,
        orig_path: None,
        untracked: false,
        conflicted,
    })
}

/// 解析 `git status --porcelain=v2 --branch -z` 输出。
fn parse_git_status(stdout: &[u8]) -> Result<GitStatus, WorkspaceAccessError> {
    let text = String::from_utf8(stdout.to_vec())
        .map_err(|_| WorkspaceAccessError::Io("git status output is not valid UTF-8".to_owned()))?;
    let mut branch = None;
    let mut head = None;
    let mut detached = false;
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut hidden_sensitive = false;
    let mut records = text.split('\0');
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        if let Some(header) = record.strip_prefix("# ") {
            if let Some(oid) = header.strip_prefix("branch.oid ") {
                if oid != "(initial)" {
                    head = Some(oid.to_owned());
                }
            } else if let Some(name) = header.strip_prefix("branch.head ") {
                if name == "(detached)" {
                    detached = true;
                } else {
                    branch = Some(name.to_owned());
                }
            }
            continue;
        }
        let entry = if let Some(path) = record.strip_prefix("? ") {
            Some(GitStatusEntry {
                status: "??".to_owned(),
                path: path.to_owned(),
                orig_path: None,
                untracked: true,
                conflicted: false,
            })
        } else if let Some(rest) = record.strip_prefix("1 ") {
            status_entry(rest, false, false)
        } else if let Some(rest) = record.strip_prefix("u ") {
            status_entry(rest, false, true)
        } else if let Some(rest) = record.strip_prefix("2 ") {
            // --no-renames 下不会出现；防御性解析：原始路径是下一个 NUL 记录。
            let original = records.next().map(str::to_owned);
            status_entry(rest, true, false).map(|mut entry| {
                entry.orig_path = original;
                entry
            })
        } else {
            None
        };
        let Some(entry) = entry else {
            continue;
        };
        if is_sensitive_git_path(&entry.path)
            || entry
                .orig_path
                .as_deref()
                .is_some_and(is_sensitive_git_path)
        {
            hidden_sensitive = true;
            continue;
        }
        if entries.len() >= GIT_MAX_STATUS_ENTRIES {
            truncated = true;
            break;
        }
        entries.push(entry);
    }
    // 客户端的 clean 不变量是 entries.is_empty() && !truncated；隐藏敏感条目时用 truncated
    // 表示结果不完整，既不会错误地声称仓库干净，也保持现有协议校验通过。
    if hidden_sensitive {
        truncated = true;
    }
    Ok(GitStatus {
        branch,
        head,
        detached,
        clean: entries.is_empty() && !truncated,
        entries,
        truncated,
    })
}

/// 解析工作区候选根目录（环境值优先，其次 `<data_dir>/workspace`），不创建目录。
pub fn resolve_workspace_path(
    data_dir: &Path,
    env_override: Option<&OsStr>,
) -> Result<PathBuf, WorkspaceError> {
    let configured = env_override.filter(|value| !value.to_string_lossy().trim().is_empty());
    match configured {
        Some(raw) => {
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                return Err(WorkspaceError::RelativeRoot);
            }
            if path.parent().is_none() || path.file_name().is_none() {
                return Err(WorkspaceError::FilesystemRoot);
            }
            Ok(path)
        }
        None => {
            if data_dir.as_os_str().is_empty() {
                return Err(WorkspaceError::EmptyDataDir);
            }
            Ok(data_dir.join(WORKSPACE_DIR_NAME))
        }
    }
}

/// 解析并创建工作区目录；`env_override` 是已读取的环境变量值，空白值视为未设置。
pub fn prepare_workspace(
    data_dir: &Path,
    env_override: Option<&OsStr>,
) -> Result<Workspace, WorkspaceError> {
    let root = resolve_workspace_path(data_dir, env_override)?;
    Workspace::prepare(&root)
}

/// 进程环境中的工作区覆盖值；空/空白值视为未设置。
pub fn workspace_root_override_from_env() -> Option<OsString> {
    env::var_os(WORKSPACE_ROOT_ENV).filter(|value| !value.to_string_lossy().trim().is_empty())
}

/// 构造包含五个工作区工具的注册表；只有 `write_file` 与 `edit_file` 需要审批。
pub fn tool_registry(workspace: Arc<Workspace>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            ListFilesTool {
                workspace: Arc::clone(&workspace),
            },
            false,
        )
        .expect("list_files tool name must be unique");
    registry
        .register(
            ReadFileTool {
                workspace: Arc::clone(&workspace),
            },
            false,
        )
        .expect("read_file tool name must be unique");
    registry
        .register(
            SearchFilesTool {
                workspace: Arc::clone(&workspace),
            },
            false,
        )
        .expect("search_files tool name must be unique");
    registry
        .register(
            WriteFileTool {
                workspace: Arc::clone(&workspace),
            },
            true,
        )
        .expect("write_file tool name must be unique");
    registry
        .register(EditFileTool { workspace }, true)
        .expect("edit_file tool name must be unique");
    Arc::new(registry)
}

struct SearchState<'a> {
    root: &'a Path,
    query: &'a str,
    needle: &'a str,
    case_sensitive: bool,
    limit: usize,
    matches: Vec<SearchMatch>,
    truncated: bool,
    files_scanned: usize,
}

impl SearchState<'_> {
    fn push_match(&mut self, item: SearchMatch) -> bool {
        if self.matches.len() >= self.limit {
            self.truncated = true;
            return false;
        }
        self.matches.push(item);
        true
    }

    fn matches_text(&self, text: &str) -> bool {
        if self.case_sensitive {
            text.contains(self.query)
        } else {
            text.to_lowercase().contains(self.needle)
        }
    }

    fn search_file(&mut self, file: &Path, relative: &mut [String]) {
        if self.files_scanned >= SEARCH_MAX_FILES {
            self.truncated = true;
            return;
        }
        self.files_scanned += 1;
        let Some(name) = relative.last().cloned() else {
            return;
        };
        let path = display_relative(relative);
        if self.matches_text(&name)
            && !self.push_match(SearchMatch {
                kind: SearchMatchKind::Name,
                path: path.clone(),
                line: None,
                text: None,
            })
        {
            return;
        }
        let Ok(Some(text)) = read_search_text(file) else {
            return;
        };
        for (index, line) in text.lines().enumerate() {
            if self.matches_text(line) {
                let item = SearchMatch {
                    kind: SearchMatchKind::Content,
                    path: path.clone(),
                    line: Some(index + 1),
                    text: Some(clip_search_line(line)),
                };
                if !self.push_match(item) {
                    break;
                }
            }
        }
    }

    fn walk_dir(
        &mut self,
        dir: &Path,
        relative: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), WorkspaceAccessError> {
        if self.truncated {
            return Ok(());
        }
        let current = display_relative(relative);
        let read_dir = fs::read_dir(dir).map_err(|error| io_error("search", &current, &error))?;
        let mut children = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|error| io_error("search", &current, &error))?;
            children.push(entry);
        }
        children.sort_by_key(fs::DirEntry::file_name);
        for entry in children {
            if self.truncated {
                break;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if is_sensitive_component(name) {
                continue;
            }
            relative.push(name.to_owned());
            let child_display = relative.join("/");
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    relative.pop();
                    return Err(io_error("search", &child_display, &error));
                }
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                relative.pop();
                continue;
            }
            if file_type.is_file() {
                self.search_file(&entry.path(), relative);
            } else if file_type.is_dir()
                && depth > 0
                && let Ok(canonical) = fs::canonicalize(entry.path())
                && is_within(self.root, &canonical)
            {
                self.walk_dir(&canonical, relative, depth - 1)?;
            }
            relative.pop();
        }
        Ok(())
    }
}

fn read_search_text(path: &Path) -> io::Result<Option<String>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > SEARCH_MAX_FILE_BYTES as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(SEARCH_MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > SEARCH_MAX_FILE_BYTES || bytes.contains(&0) {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text.as_str());
    Ok(Some(text.to_owned()))
}

fn clip_search_line(line: &str) -> String {
    if line.len() <= SEARCH_MAX_LINE_BYTES {
        line.to_owned()
    } else {
        format!(
            "{}...",
            truncate_utf8_to(line, SEARCH_MAX_LINE_BYTES.saturating_sub(3))
        )
    }
}

fn detect_line_ending(text: &str) -> &'static str {
    let bytes = text.as_bytes();
    let mut saw_crlf = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                saw_crlf = true;
                index += 2;
                continue;
            }
            b'\n' => return "lf",
            _ => {}
        }
        index += 1;
    }
    if saw_crlf { "crlf" } else { "lf" }
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn collect_entries(
    root: &Path,
    dir: &Path,
    relative: &mut Vec<String>,
    depth: usize,
    limit: usize,
    entries: &mut Vec<WorkspaceEntry>,
    truncated: &mut bool,
) -> Result<(), WorkspaceAccessError> {
    if depth == 0 {
        return Ok(());
    }
    let current = display_relative(relative);
    let read_dir = fs::read_dir(dir).map_err(|error| io_error("list", &current, &error))?;
    let mut children = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|error| io_error("list", &current, &error))?;
        children.push(entry);
    }
    children.sort_by_key(fs::DirEntry::file_name);
    for entry in children {
        if entries.len() >= limit {
            *truncated = true;
            return Ok(());
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let name = name.to_owned();
        if is_sensitive_component(&name) {
            continue;
        }
        relative.push(name.clone());
        let child_display = relative.join("/");
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) => {
                relative.pop();
                return Err(io_error("list", &child_display, &error));
            }
        };
        let file_type = metadata.file_type();
        let (kind, size) = if file_type.is_symlink() {
            (WorkspaceEntryKind::Symlink, None)
        } else if file_type.is_dir() {
            (WorkspaceEntryKind::Directory, None)
        } else if file_type.is_file() {
            (WorkspaceEntryKind::File, Some(metadata.len()))
        } else {
            (WorkspaceEntryKind::Other, None)
        };
        let descend = kind == WorkspaceEntryKind::Directory && depth > 1;
        entries.push(WorkspaceEntry {
            name,
            path: child_display,
            kind,
            size,
        });
        if descend && fs::canonicalize(entry.path()).is_ok_and(|path| is_within(root, &path)) {
            collect_entries(
                root,
                &entry.path(),
                relative,
                depth - 1,
                limit,
                entries,
                truncated,
            )?;
        }
        relative.pop();
        if *truncated {
            return Ok(());
        }
    }
    Ok(())
}

fn display_relative(relative: &[String]) -> String {
    if relative.is_empty() {
        ".".to_owned()
    } else {
        relative.join("/")
    }
}

struct ListFilesTool {
    workspace: Arc<Workspace>,
}

impl ListFilesTool {
    fn call(&self, arguments: Map<String, Value>) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["path", "depth", "limit"])?;
        let path = match optional_string(&arguments, "path")? {
            Some("") => return Err(empty_path_error()),
            Some(path) => path,
            None => ".",
        };
        let depth = bounded_integer(
            &arguments,
            "depth",
            LIST_DEFAULT_DEPTH as u64,
            LIST_MAX_DEPTH as u64,
        )?;
        let limit = bounded_integer(
            &arguments,
            "limit",
            LIST_DEFAULT_LIMIT as u64,
            LIST_MAX_LIMIT as u64,
        )?;
        let listing = self
            .workspace
            .list_entries(path, depth as usize, limit as usize)
            .map_err(tool_error)?;
        serde_json::to_string(&listing)
            .map_err(|error| ToolError::new(format!("failed to encode directory listing: {error}")))
    }
}

impl Tool for ListFilesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: LIST_FILES_TOOL.to_owned(),
            description: format!(
                "List files and directories inside the local workspace. Paths are relative to the workspace root and cannot leave it. Returns at most `limit` entries (default {LIST_DEFAULT_LIMIT}, max {LIST_MAX_LIMIT}), up to `depth` levels (default {LIST_DEFAULT_DEPTH}, max {LIST_MAX_DEPTH}) and caps the JSON result at {} KiB. Each entry has name, workspace-relative path, type (file, directory, symlink, other) and, for files, size in bytes. Use \".\" for the workspace root. Symlinks and junctions are listed but never followed outside the workspace.",
                LIST_MAX_RESULT_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path relative to the workspace root. Defaults to \".\"."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": LIST_MAX_DEPTH,
                        "description": "Directory levels to include: 1 lists only direct children. Defaults to 1."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": LIST_MAX_LIMIT,
                        "description": "Maximum number of entries to return. Defaults to 100."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let result = self.call(arguments);
        Box::pin(async move { result })
    }
}

struct ReadFileTool {
    workspace: Arc<Workspace>,
}

impl ReadFileTool {
    fn call(&self, arguments: Map<String, Value>) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["path"])?;
        let path = required_string(&arguments, "path")?;
        if path.is_empty() {
            return Err(empty_path_error());
        }
        self.workspace
            .read_text_file(path)
            .map(|file| file.content)
            .map_err(tool_error)
    }
}

impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: READ_FILE_TOOL.to_owned(),
            description: format!(
                "Read a UTF-8 text file inside the local workspace. The path must be relative to the workspace root; absolute paths, '..', NUL, Windows reserved names, and symlinks or junctions that resolve outside the workspace are rejected. Binary files and files larger than {} KiB ({} bytes) are rejected. Returns the raw file text.",
                READ_FILE_MAX_BYTES / 1024,
                READ_FILE_MAX_BYTES
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path relative to the workspace root."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let result = self.call(arguments);
        Box::pin(async move { result })
    }
}

struct SearchFilesTool {
    workspace: Arc<Workspace>,
}

impl SearchFilesTool {
    fn call(&self, arguments: Map<String, Value>) -> Result<String, ToolError> {
        reject_unknown_arguments(
            &arguments,
            &["query", "path", "depth", "limit", "case_sensitive"],
        )?;
        let query = required_string(&arguments, "query")?;
        let path = match optional_string(&arguments, "path")? {
            Some("") => return Err(empty_path_error()),
            Some(path) => path,
            None => ".",
        };
        let depth = bounded_nonnegative_integer(
            &arguments,
            "depth",
            SEARCH_DEFAULT_DEPTH as u64,
            SEARCH_MAX_DEPTH as u64,
        )?;
        let limit = bounded_integer(
            &arguments,
            "limit",
            SEARCH_DEFAULT_LIMIT as u64,
            SEARCH_MAX_LIMIT as u64,
        )?;
        let case_sensitive = optional_bool(&arguments, "case_sensitive")?.unwrap_or(false);
        let results = self
            .workspace
            .search_files(path, query, case_sensitive, depth as usize, limit as usize)
            .map_err(tool_error)?;
        serde_json::to_string(&results)
            .map_err(|error| ToolError::new(format!("failed to encode search results: {error}")))
    }
}

impl Tool for SearchFilesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SEARCH_FILES_TOOL.to_owned(),
            description: format!(
                "Search file names and UTF-8 text contents inside the local workspace using a literal case-insensitive substring (set case_sensitive=true for an exact-case match; this is not a regex). Paths are relative to the workspace root and cannot leave it. Returns up to `limit` matches (default {SEARCH_DEFAULT_LIMIT}, max {SEARCH_MAX_LIMIT}) from at most `depth` directory levels below `path` (0 scans only files directly in it; default {SEARCH_DEFAULT_DEPTH}, max {SEARCH_MAX_DEPTH}), caps the JSON result at {} KiB, scans at most {SEARCH_MAX_FILES} files, and clips long matching lines. Content matching skips binary files, invalid UTF-8 files, files larger than {} KiB, and unreadable files; file name matches still work for those files. Symlinks and junctions are never followed or matched, and links are skipped during traversal. Sensitive paths are also skipped entirely (neither name nor content is matched): .git, .ssh, .gnupg, .aws, .azure, .kube, .svn and .hg directories; .env, .env.*, private key files, certificate/keystore extensions and credential files. Each match has kind (name or content), workspace-relative path, and for content matches the 1-based line and clipped line text.",
                SEARCH_MAX_RESULT_BYTES / 1024,
                SEARCH_MAX_FILE_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": SEARCH_MAX_QUERY_BYTES,
                        "description": "Non-empty literal substring to find in file names and text lines. Must not contain line breaks."
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory path relative to the workspace root. Defaults to \".\"."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": SEARCH_MAX_DEPTH,
                        "description": "Maximum directory levels below `path` to traverse. 0 scans only files directly in `path`. Defaults to 8."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": SEARCH_MAX_LIMIT,
                        "description": "Maximum number of matches to return. Defaults to 50."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Match exact case when true; defaults to false (case-insensitive)."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let result = self.call(arguments);
        Box::pin(async move { result })
    }
}

struct WriteFileTool {
    workspace: Arc<Workspace>,
}

impl WriteFileTool {
    fn call(&self, arguments: Map<String, Value>) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["path", "content"])?;
        let path = required_string(&arguments, "path")?;
        let content = required_string(&arguments, "content")?;
        if path.is_empty() {
            return Err(empty_path_error());
        }
        self.workspace.write(path, content).map_err(tool_error)
    }
}

impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: WRITE_FILE_TOOL.to_owned(),
            description: format!(
                "Create or replace a UTF-8 text file inside the local workspace. This tool requires user approval before it runs. The path must be relative to the workspace root; absolute paths, '..', NUL, Windows reserved names, and symlinks or junctions that resolve outside the workspace are rejected. Content is limited to {} KiB ({} bytes). Missing parent directories are created and the file is written atomically (temporary file in the same directory, then rename). Existing symlink targets are not overwritten. Returns JSON with the workspace-relative path, bytes written, and whether an existing file was replaced.",
                WRITE_FILE_MAX_BYTES / 1024,
                WRITE_FILE_MAX_BYTES
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path relative to the workspace root."
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete UTF-8 text content (at most 256 KiB). Replaces any existing file."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let result = self.call(arguments);
        Box::pin(async move { result })
    }
}

struct EditFileTool {
    workspace: Arc<Workspace>,
}

impl EditFileTool {
    fn call(&self, arguments: Map<String, Value>) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["path", "old_text", "new_text"])?;
        let path = required_string(&arguments, "path")?;
        let old_text = required_string(&arguments, "old_text")?;
        let new_text = required_string(&arguments, "new_text")?;
        if path.is_empty() {
            return Err(empty_path_error());
        }
        self.workspace
            .edit(path, old_text, new_text)
            .map_err(tool_error)
    }
}

impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: EDIT_FILE_TOOL.to_owned(),
            description: format!(
                "Edit an existing UTF-8 text file inside the local workspace by replacing exactly one literal match. This tool requires user approval before it runs. `old_text` must occur exactly once after newline normalization; provide more surrounding text if it is ambiguous. Paths are relative to the workspace root; absolute paths, '..', NUL, Windows reserved names, symlinks, junctions and files outside the workspace are rejected. The file must be an existing regular file of at most {} KiB ({} bytes), and the resulting content must stay within the same limit. UTF-8 BOM is preserved. LF arguments edit CRLF files without changing CRLF line endings; files whose line endings are all CRLF are written back as CRLF, otherwise line endings are normalized to LF. The file is written atomically (temporary file in the same directory, then rename). Returns JSON with the workspace-relative path, bytes written, replacements count (1), 1-based matched line, and newline style (lf or crlf).",
                EDIT_FILE_MAX_BYTES / 1024,
                EDIT_FILE_MAX_BYTES
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Existing file path relative to the workspace root."
                    },
                    "old_text": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Literal text to replace. Must match exactly one location; use LF in this argument even for CRLF files."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text. Empty string deletes the matched text. Use LF newlines."
                    }
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let result = self.call(arguments);
        Box::pin(async move { result })
    }
}

fn reject_unknown_arguments(
    arguments: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ToolError> {
    if let Some(unknown) = arguments
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
    {
        return Err(ToolError::new(format!(
            "unknown argument '{unknown}'; allowed arguments: {}",
            allowed.join(", ")
        )));
    }
    Ok(())
}

fn required_string<'a>(
    arguments: &'a Map<String, Value>,
    name: &str,
) -> Result<&'a str, ToolError> {
    match arguments.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(ToolError::new(format!(
            "argument '{name}' must be a string"
        ))),
        None => Err(ToolError::new(format!(
            "missing required argument '{name}'"
        ))),
    }
}

fn optional_string<'a>(
    arguments: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, ToolError> {
    match arguments.get(name) {
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ToolError::new(format!(
            "argument '{name}' must be a string"
        ))),
        None => Ok(None),
    }
}

fn optional_bool(arguments: &Map<String, Value>, name: &str) -> Result<Option<bool>, ToolError> {
    match arguments.get(name) {
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::new(format!(
            "argument '{name}' must be a boolean"
        ))),
        None => Ok(None),
    }
}

fn bounded_integer(
    arguments: &Map<String, Value>,
    name: &str,
    default: u64,
    max: u64,
) -> Result<u64, ToolError> {
    let Some(value) = arguments.get(name) else {
        return Ok(default);
    };
    let Some(number) = value.as_u64() else {
        return Err(ToolError::new(format!(
            "argument '{name}' must be an integer between 1 and {max}"
        )));
    };
    if !(1..=max).contains(&number) {
        return Err(ToolError::new(format!(
            "argument '{name}' must be between 1 and {max}"
        )));
    }
    Ok(number)
}

fn bounded_nonnegative_integer(
    arguments: &Map<String, Value>,
    name: &str,
    default: u64,
    max: u64,
) -> Result<u64, ToolError> {
    let Some(value) = arguments.get(name) else {
        return Ok(default);
    };
    let Some(number) = value.as_u64() else {
        return Err(ToolError::new(format!(
            "argument '{name}' must be an integer between 0 and {max}"
        )));
    };
    if number > max {
        return Err(ToolError::new(format!(
            "argument '{name}' must be between 0 and {max}"
        )));
    }
    Ok(number)
}

fn empty_path_error() -> ToolError {
    ToolError::new("path must not be empty; use a relative path inside the workspace")
}

/// 把带类别的访问错误转换成内置工具使用的错误（文案保持不变）。
fn tool_error(error: WorkspaceAccessError) -> ToolError {
    ToolError::new(error.to_string())
}

fn path_access_error(error: PlatformError) -> WorkspaceAccessError {
    let message = match error {
        PlatformError::EmptyPath => {
            "path must not be empty; use a relative path inside the workspace".to_owned()
        }
        PlatformError::NulInPath => "path must not contain NUL bytes".to_owned(),
        PlatformError::AbsolutePath(_) | PlatformError::DrivePrefix(_) => {
            "path must be relative to the workspace root; absolute paths and drive prefixes are not allowed".to_owned()
        }
        PlatformError::StreamSeparator(_) => {
            "path must not contain ':' (alternate data streams are not allowed)".to_owned()
        }
        PlatformError::ReservedDeviceName(_) => {
            "path uses a Windows reserved device name, which is not allowed".to_owned()
        }
        PlatformError::PathEscapesRoot(_) => {
            "path must stay inside the workspace root; '..' and escaping paths are not allowed"
                .to_owned()
        }
        PlatformError::NoFileName(_) => "path must name an entry inside the workspace".to_owned(),
        _ => "path is not allowed; use a relative path inside the workspace".to_owned(),
    };
    WorkspaceAccessError::InvalidPath(message)
}

fn io_error(action: &str, rel: &str, error: &io::Error) -> WorkspaceAccessError {
    let reason = match error.kind() {
        io::ErrorKind::NotFound => "not found".to_owned(),
        io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        io::ErrorKind::AlreadyExists => "already exists".to_owned(),
        io::ErrorKind::InvalidInput => "invalid path".to_owned(),
        io::ErrorKind::InvalidData => "invalid data".to_owned(),
        _ => "the filesystem rejected the operation".to_owned(),
    };
    let message = format!("cannot {action} '{rel}': {reason}");
    if error.kind() == io::ErrorKind::NotFound {
        WorkspaceAccessError::NotFound(message)
    } else {
        WorkspaceAccessError::Io(message)
    }
}

fn platform_error(action: &str, rel: &str, error: PlatformError) -> WorkspaceAccessError {
    match error {
        PlatformError::Io(error) => io_error(action, rel, &error),
        _ => WorkspaceAccessError::Io(format!(
            "cannot {action} '{rel}': the filesystem rejected the path"
        )),
    }
}

fn escape_error(action: &str, rel: &str, subject: &str) -> WorkspaceAccessError {
    WorkspaceAccessError::InvalidPath(format!(
        "cannot {action} '{rel}': {subject} escapes the workspace root through a symbolic link or junction"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use tokio::sync::mpsc;

    use crate::{
        AgentRuntime, ApprovalDecision, ApprovalFuture, ApprovalGate, ApprovalRequest,
        CancelHandle, EventType, MockProvider, MockStep, ProviderEvent, ProviderMessage, RunEvent,
        ToolApproval, ToolCall, TurnOutcome, TurnRequest, TurnStatus, Usage,
    };

    use super::*;

    /// 仅测试使用的临时目录，避免为 engine 引入新的 dev-dependency。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn tempdir() -> io::Result<TempDir> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let name = format!(
                "chiron-engine-workspace-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match fs::create_dir(&path) {
                Ok(()) => return Ok(TempDir { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a unique test directory",
        ))
    }

    fn args(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("test arguments must be an object: {other}"),
        }
    }

    fn prepared_workspace() -> (TempDir, Arc<Workspace>) {
        let dir = tempdir().expect("create temp dir");
        let data_dir = dir.path().join("data");
        let workspace = prepare_workspace(&data_dir, None).expect("prepare temp workspace");
        assert!(workspace.root().is_absolute());
        (dir, Arc::new(workspace))
    }

    fn call_list(workspace: &Arc<Workspace>, arguments: Value) -> Result<String, ToolError> {
        ListFilesTool {
            workspace: Arc::clone(workspace),
        }
        .call(args(arguments))
    }

    fn call_read(workspace: &Arc<Workspace>, arguments: Value) -> Result<String, ToolError> {
        ReadFileTool {
            workspace: Arc::clone(workspace),
        }
        .call(args(arguments))
    }

    fn call_write(workspace: &Arc<Workspace>, arguments: Value) -> Result<String, ToolError> {
        WriteFileTool {
            workspace: Arc::clone(workspace),
        }
        .call(args(arguments))
    }

    fn call_search(workspace: &Arc<Workspace>, arguments: Value) -> Result<String, ToolError> {
        SearchFilesTool {
            workspace: Arc::clone(workspace),
        }
        .call(args(arguments))
    }

    fn call_edit(workspace: &Arc<Workspace>, arguments: Value) -> Result<String, ToolError> {
        EditFileTool {
            workspace: Arc::clone(workspace),
        }
        .call(args(arguments))
    }

    #[test]
    fn sensitive_path_helper_covers_required_names_prefixes_and_extensions() {
        for name in [
            ".git",
            ".SSH",
            ".gnupg",
            ".aws",
            ".azure",
            ".kube",
            ".svn",
            ".hg",
            ".env",
            ".env.local",
            ".ENV.production",
            ".npmrc",
            ".netrc",
            ".pypirc",
            ".git-credentials",
            ".htpasswd",
            "id_rsa",
            "id_rsa.pub",
            "ID_ED25519",
            "id_dsa.backup",
            "id_ecdsa",
            "credentials",
            "credentials.json",
            "credentials-copy.txt",
            "secrets",
            "secrets.json",
            "secrets.toml",
            "foo.pem",
            "foo.KEY",
            "foo.p12",
            "foo.pfx",
            "foo.jks",
            "foo.keystore",
            "foo.kdbx",
            "foo.ppk",
            ".git.",
            ".env ",
        ] {
            assert!(is_sensitive_component(name), "{name:?} must be sensitive");
        }
        for name in [
            "src",
            "README.md",
            "notes.txt",
            "monkey.pem.txt",
            "server.key.txt",
            "environment.txt",
            ".envrc",
            "secretsmanager.txt",
            "mycredentials.txt",
        ] {
            assert!(
                !is_sensitive_component(name),
                "{name:?} must remain an ordinary path component"
            );
        }
        assert!(is_sensitive_git_path("src/.env"));
        assert!(is_sensitive_git_path("keys/server.pem"));
        assert!(!is_sensitive_git_path("src/main.rs"));
        assert!(git_diff_header_has_sensitive_path(
            "diff --git a/.env  b/.env "
        ));
        assert!(git_diff_header_has_sensitive_path(
            "diff --git a/foo.pem. b/foo.pem."
        ));
        assert!(git_diff_header_has_sensitive_path(
            "diff --git \"a/my dir/.ssh/config\" \"b/my dir/.ssh/config\""
        ));
        assert!(!git_diff_header_has_sensitive_path(
            "diff --git a/src/keep.txt b/src/keep.txt"
        ));
        assert!(!git_diff_header_has_sensitive_path(
            "diff --git a/foo.pem.bak b/foo.pem.bak"
        ));
    }

    #[test]
    fn workspace_tools_reject_sensitive_paths_and_hide_them_from_lists_and_search() {
        let (_dir, workspace) = prepared_workspace();
        let root = workspace.root().to_path_buf();
        let sensitive = [
            (".git/config", "GIT-TOOL-SECRET"),
            (".env", "ENV-TOOL-SECRET"),
            (".ssh/id_rsa", "SSH-TOOL-SECRET"),
            ("secrets.json", "SECRETS-TOOL-SECRET"),
            ("foo.pem", "PEM-TOOL-SECRET"),
            ("notes/.env", "NESTED-ENV-TOOL-SECRET"),
        ];
        for &(path, marker) in &sensitive {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("create sensitive parent");
            }
            fs::write(&target, marker).expect("write sensitive fixture");
        }
        fs::write(root.join("safe.txt"), "safe-before\n").expect("write ordinary fixture");

        for &(path, marker) in &sensitive {
            let read = call_read(&workspace, json!({"path": path}))
                .expect_err("read_file must reject a sensitive path");
            assert!(
                read.message.contains("sensitive"),
                "{path}: {}",
                read.message
            );
            assert!(!read.message.contains(marker), "{path}: {}", read.message);

            let write = call_write(&workspace, json!({"path": path, "content": "pwned"}))
                .expect_err("write_file must reject a sensitive path");
            assert!(
                write.message.contains("sensitive"),
                "{path}: {}",
                write.message
            );

            let edit = call_edit(
                &workspace,
                json!({"path": path, "old_text": "TOOL-SECRET", "new_text": "pwned"}),
            )
            .expect_err("edit_file must reject a sensitive path");
            assert!(
                edit.message.contains("sensitive"),
                "{path}: {}",
                edit.message
            );

            let list = call_list(&workspace, json!({"path": path}))
                .expect_err("list_files must reject a sensitive path");
            assert!(
                list.message.contains("sensitive"),
                "{path}: {}",
                list.message
            );

            let search = call_search(&workspace, json!({"query": "TOOL-SECRET", "path": path}))
                .expect_err("search_files must reject a sensitive path");
            assert!(
                search.message.contains("sensitive"),
                "{path}: {}",
                search.message
            );

            assert_eq!(
                fs::read_to_string(root.join(path)).expect("read sensitive fixture"),
                marker,
                "{path} must not be modified"
            );
        }

        let listing = call_list(&workspace, json!({"depth": 3})).expect("list ordinary workspace");
        assert!(listing.contains("\"path\":\"safe.txt\""), "{listing}");
        for &(path, marker) in &sensitive {
            assert!(
                !listing.contains(path),
                "{path} leaked in list output: {listing}"
            );
            assert!(
                !listing.contains(marker),
                "sensitive content leaked in listing"
            );
        }
        for forbidden in [".git", ".ssh", ".env", "secrets.json", "foo.pem", "id_rsa"] {
            assert!(
                !listing.contains(forbidden),
                "{forbidden} leaked in listing"
            );
        }

        let search = call_search(
            &workspace,
            json!({"query": "TOOL-SECRET", "depth": SEARCH_MAX_DEPTH}),
        )
        .expect("search ordinary workspace");
        for &(path, marker) in &sensitive {
            assert!(!search.contains(path), "{path} leaked in search output");
            assert!(
                !search.contains(marker),
                "sensitive content leaked in search"
            );
        }

        // 普通工具读写/编辑/搜索仍正常。
        assert_eq!(
            call_read(&workspace, json!({"path": "safe.txt"})).expect("read ordinary file"),
            "safe-before\n"
        );
        let written: Value = serde_json::from_str(
            &call_write(
                &workspace,
                json!({"path": "safe.txt", "content": "safe-write\n"}),
            )
            .expect("write ordinary file"),
        )
        .expect("write result JSON");
        assert_eq!(written["path"], "safe.txt");
        assert_eq!(written["replaced"], true);
        let edited: Value = serde_json::from_str(
            &call_edit(
                &workspace,
                json!({"path": "safe.txt", "old_text": "safe-write", "new_text": "safe-edited"}),
            )
            .expect("edit ordinary file"),
        )
        .expect("edit result JSON");
        assert_eq!(edited["replacements"], 1);
        let found: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "safe-edited"}))
                .expect("search ordinary file"),
        )
        .expect("search result JSON");
        let matches = found["matches"].as_array().expect("matches array");
        assert_eq!(matches.len(), 1, "{found}");
        assert_eq!(matches[0]["path"], "safe.txt");
    }

    #[test]
    fn writes_reads_and_lists_relative_paths_inside_the_workspace() {
        let (_dir, workspace) = prepared_workspace();
        let content = "hello 世界\nsecond line\n";
        let written: Value = serde_json::from_str(
            &call_write(
                &workspace,
                json!({"path": "notes/2026/todo.txt", "content": content}),
            )
            .expect("write nested file"),
        )
        .expect("write result json");
        assert_eq!(written["path"], "notes/2026/todo.txt");
        assert_eq!(written["bytes"].as_u64(), Some(content.len() as u64));
        assert_eq!(written["replaced"].as_bool(), Some(false));
        assert_eq!(
            fs::read_to_string(workspace.root().join("notes/2026/todo.txt")).unwrap(),
            content
        );

        // 覆盖写先写同目录临时文件再 rename，不残留临时文件。
        let replaced: Value = serde_json::from_str(
            &call_write(
                &workspace,
                json!({"path": "notes/2026/todo.txt", "content": "replaced"}),
            )
            .expect("overwrite file"),
        )
        .expect("overwrite result json");
        assert_eq!(replaced["replaced"].as_bool(), Some(true));
        assert_eq!(
            fs::read_to_string(workspace.root().join("notes/2026/todo.txt")).unwrap(),
            "replaced"
        );
        let leftovers: Vec<_> = fs::read_dir(workspace.root().join("notes/2026"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![OsString::from("todo.txt")]);

        let root_listing: Value =
            serde_json::from_str(&call_list(&workspace, json!({})).expect("list root")).unwrap();
        assert_eq!(root_listing["path"], ".");
        assert_eq!(root_listing["depth"].as_u64(), Some(1));
        assert_eq!(root_listing["limit"].as_u64(), Some(100));
        assert_eq!(root_listing["truncated"].as_bool(), Some(false));
        let entries = root_listing["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "notes");
        assert_eq!(entries[0]["path"], "notes");
        assert_eq!(entries[0]["type"], "directory");
        assert!(entries[0].get("size").is_none());

        let nested: Value = serde_json::from_str(
            &call_list(&workspace, json!({"path": "./notes\\2026", "depth": 2}))
                .expect("list nested directory"),
        )
        .unwrap();
        assert_eq!(nested["path"], "notes/2026");
        let entries = nested["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], "notes/2026/todo.txt");
        assert_eq!(entries[0]["type"], "file");
        assert_eq!(entries[0]["size"].as_u64(), Some("replaced".len() as u64));

        assert_eq!(
            call_read(&workspace, json!({"path": "notes/2026/todo.txt"})).unwrap(),
            "replaced"
        );
        assert!(call_read(&workspace, json!({"path": "."})).is_err());
        assert!(call_list(&workspace, json!({"path": "."})).is_ok());
        assert!(call_write(&workspace, json!({"path": ".", "content": "nope"})).is_err());
        assert!(call_list(&workspace, json!({"path": "notes/2026/todo.txt"})).is_err());
        assert!(call_read(&workspace, json!({"path": "notes"})).is_err());
        assert!(call_read(&workspace, json!({"path": "missing.txt"})).is_err());
    }

    #[test]
    fn rejects_unsafe_paths_without_echoing_absolute_paths() {
        let (_dir, workspace) = prepared_workspace();
        let root_text = workspace.root().to_string_lossy().into_owned();
        let outside_probe = workspace.root().parent().unwrap().join("outside-probe.txt");
        let outside_text = outside_probe.to_string_lossy().into_owned();
        let unsafe_paths = [
            "",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "\\\\server\\share\\file.txt",
            "..",
            "../outside.txt",
            "a/../../outside.txt",
            "nested/..\\..\\outside.txt",
            "bad\0name.txt",
            "CON",
            "aux.txt",
            "nested/LPT1",
            "file.txt:stream",
            "nested/C:/windows",
        ];
        for path in unsafe_paths {
            let read_error = call_read(&workspace, json!({"path": path}))
                .expect_err("unsafe read path must be rejected");
            let list_error = call_list(&workspace, json!({"path": path}))
                .expect_err("unsafe list path must be rejected");
            let write_error = call_write(&workspace, json!({"path": path, "content": "x"}))
                .expect_err("unsafe write path must be rejected");
            let search_error = call_search(&workspace, json!({"query": "x", "path": path}))
                .expect_err("unsafe search path must be rejected");
            let edit_error = call_edit(
                &workspace,
                json!({"path": path, "old_text": "x", "new_text": "y"}),
            )
            .expect_err("unsafe edit path must be rejected");
            for error in [
                &read_error,
                &list_error,
                &write_error,
                &search_error,
                &edit_error,
            ] {
                assert!(
                    !error.message.contains(&root_text),
                    "error leaked the workspace root: {}",
                    error.message
                );
                assert!(
                    !error.message.contains(&outside_text),
                    "error leaked an outside path: {}",
                    error.message
                );
            }
        }
        assert!(
            call_read(&workspace, json!({"path": "/etc/passwd"}))
                .unwrap_err()
                .message
                .contains("relative")
        );
        assert!(
            call_read(&workspace, json!({"path": "../outside.txt"}))
                .unwrap_err()
                .message
                .contains("inside the workspace")
        );
        assert!(
            call_read(&workspace, json!({"path": "bad\0name.txt"}))
                .unwrap_err()
                .message
                .contains("NUL")
        );
        assert!(
            call_read(&workspace, json!({"path": "CON"}))
                .unwrap_err()
                .message
                .contains("reserved")
        );
        assert!(
            call_read(&workspace, json!({"path": ""}))
                .unwrap_err()
                .message
                .contains("empty")
        );
        assert!(
            !outside_probe.exists(),
            "rejected writes must not create files outside or inside the workspace"
        );
        assert_eq!(
            fs::read_dir(workspace.root()).unwrap().count(),
            0,
            "rejected calls must not create entries inside the workspace"
        );
    }

    #[cfg(not(windows))]
    fn create_file_link(original: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(original, link).is_ok()
    }

    #[cfg(windows)]
    fn create_file_link(original: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(original, link).is_ok()
    }

    #[cfg(not(windows))]
    fn create_dir_link(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn create_dir_link(target: &Path, link: &Path) -> bool {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        // 创建目录联接（junction）不需要管理员权限；用 mklink 避免新增依赖。
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        matches!(status, Ok(status) if status.success()) && link.exists()
    }

    #[test]
    fn symlinks_and_junctions_cannot_escape_the_workspace() {
        let dir = tempdir().expect("create temp dir");
        let data_dir = dir.path().join("data");
        let workspace =
            Arc::new(prepare_workspace(&data_dir, None).expect("prepare temp workspace"));
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).expect("create outside directory");
        fs::write(outside.join("secret.txt"), "outside-secret").expect("write outside secret");

        let file_link = workspace.root().join("escape-file.txt");
        let file_linked = create_file_link(&outside.join("secret.txt"), &file_link);
        if file_linked {
            let error = call_read(&workspace, json!({"path": "escape-file.txt"}))
                .expect_err("file symlink outside the workspace must not be readable");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let error = call_write(
                &workspace,
                json!({"path": "escape-file.txt", "content": "overwritten"}),
            )
            .expect_err("file symlink outside the workspace must not be overwritten");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let results: Value = serde_json::from_str(
                &call_search(&workspace, json!({"query": "outside-secret"})).unwrap(),
            )
            .unwrap();
            assert!(
                results["matches"].as_array().unwrap().is_empty(),
                "search must not read a symlinked file outside the workspace: {results}"
            );
            let error = call_search(
                &workspace,
                json!({"query": "outside-secret", "path": "escape-file.txt"}),
            )
            .expect_err("searching a file symlink outside the workspace must fail");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let error = call_edit(
                &workspace,
                json!({
                    "path": "escape-file.txt",
                    "old_text": "outside-secret",
                    "new_text": "changed"
                }),
            )
            .expect_err("editing a file symlink outside the workspace must fail");
            assert!(error.message.contains("escapes"), "{}", error.message);
            fs::write(workspace.root().join("inside.txt"), "inside-marker")
                .expect("write inside file");
            let inside_link = workspace.root().join("inside-link.txt");
            if create_file_link(&workspace.root().join("inside.txt"), &inside_link) {
                let results: Value = serde_json::from_str(
                    &call_search(&workspace, json!({"query": "inside-marker"})).unwrap(),
                )
                .unwrap();
                assert_eq!(results["matches"].as_array().unwrap().len(), 1);
                assert_eq!(results["matches"][0]["path"], "inside.txt");
                let error = call_search(
                    &workspace,
                    json!({"query": "inside-marker", "path": "inside-link.txt"}),
                )
                .expect_err("searching an internal file symlink must fail");
                assert!(error.message.contains("symbolic link"), "{}", error.message);
                let error = call_edit(
                    &workspace,
                    json!({
                        "path": "inside-link.txt",
                        "old_text": "inside-marker",
                        "new_text": "changed"
                    }),
                )
                .expect_err("editing an internal file symlink must fail");
                assert!(error.message.contains("symbolic link"), "{}", error.message);
                assert_eq!(
                    fs::read_to_string(workspace.root().join("inside.txt")).unwrap(),
                    "inside-marker"
                );
            }
            assert_eq!(
                fs::read_to_string(outside.join("secret.txt")).unwrap(),
                "outside-secret"
            );
        } else {
            eprintln!(
                "skipping file-symlink escape checks: creating a symlink requires privileges on this host"
            );
        }

        let dir_link = workspace.root().join("escape-dir");
        let dir_linked = create_dir_link(&outside, &dir_link);
        if dir_linked {
            let error = call_read(&workspace, json!({"path": "escape-dir/secret.txt"}))
                .expect_err("directory link outside the workspace must not be readable");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let error = call_list(&workspace, json!({"path": "escape-dir"}))
                .expect_err("directory link outside the workspace must not be listed");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let error = call_write(
                &workspace,
                json!({"path": "escape-dir/new.txt", "content": "escaped"}),
            )
            .expect_err("writing through a directory link outside the workspace must fail");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let results: Value = serde_json::from_str(
                &call_search(&workspace, json!({"query": "outside-secret", "depth": 3})).unwrap(),
            )
            .unwrap();
            assert!(
                results["matches"].as_array().unwrap().is_empty(),
                "search must not descend through a directory link: {results}"
            );
            let error = call_search(
                &workspace,
                json!({"query": "outside-secret", "path": "escape-dir"}),
            )
            .expect_err("searching a directory link outside the workspace must fail");
            assert!(error.message.contains("escapes"), "{}", error.message);
            let error = call_edit(
                &workspace,
                json!({
                    "path": "escape-dir/secret.txt",
                    "old_text": "outside-secret",
                    "new_text": "changed"
                }),
            )
            .expect_err("editing through a directory link outside the workspace must fail");
            assert!(error.message.contains("escapes"), "{}", error.message);
            assert!(
                !outside.join("new.txt").exists(),
                "the write must not reach the outside directory"
            );

            let listing = call_list(&workspace, json!({"depth": 3})).expect("list workspace root");
            assert!(
                !listing.contains("secret.txt"),
                "listing must not descend through a directory link: {listing}"
            );
            assert!(listing.contains("escape-dir"));

            // 工作区内部仍可寻址的路径不受影响；同目录内其他文件可正常写入。
            call_write(&workspace, json!({"path": "inside.txt", "content": "ok"}))
                .expect("write inside workspace");
            assert_eq!(
                fs::read_to_string(workspace.root().join("inside.txt")).unwrap(),
                "ok"
            );
        } else {
            eprintln!(
                "skipping directory-symlink/junction escape checks: creating a link is not permitted on this host"
            );
        }

        if !file_linked && !dir_linked {
            eprintln!("no symlink or junction could be created on this host; escape test skipped");
        }
    }

    #[test]
    fn read_file_enforces_size_binary_and_utf8_limits() {
        let (_dir, workspace) = prepared_workspace();
        let root_text = workspace.root().to_string_lossy().into_owned();

        fs::write(
            workspace.root().join("exact.txt"),
            vec![b'a'; READ_FILE_MAX_BYTES],
        )
        .expect("write exact-size file");
        let text = call_read(&workspace, json!({"path": "exact.txt"})).expect("read exact size");
        assert_eq!(text.len(), READ_FILE_MAX_BYTES);

        let marker = "READ-SECRET-MARKER";
        let mut oversized = marker.as_bytes().to_vec();
        oversized.resize(READ_FILE_MAX_BYTES + 1, b'b');
        fs::write(workspace.root().join("big.txt"), oversized).expect("write oversized file");
        let error = call_read(&workspace, json!({"path": "big.txt"}))
            .expect_err("oversized file must be rejected");
        assert!(error.message.contains("too large"), "{}", error.message);
        assert!(error.message.contains("big.txt"), "{}", error.message);
        assert!(!error.message.contains(marker), "{}", error.message);
        assert!(!error.message.contains(&root_text), "{}", error.message);

        fs::write(workspace.root().join("binary.dat"), b"abc\0def").expect("write binary file");
        let error = call_read(&workspace, json!({"path": "binary.dat"}))
            .expect_err("NUL-containing file must be rejected");
        assert!(error.message.contains("binary"), "{}", error.message);

        fs::write(
            workspace.root().join("invalid-utf8.dat"),
            [0xFF, 0xFE, 0xFD],
        )
        .expect("write invalid UTF-8 file");
        let error = call_read(&workspace, json!({"path": "invalid-utf8.dat"}))
            .expect_err("invalid UTF-8 file must be rejected");
        assert!(error.message.contains("UTF-8"), "{}", error.message);

        fs::write(workspace.root().join("empty.txt"), b"").expect("write empty file");
        assert_eq!(
            call_read(&workspace, json!({"path": "empty.txt"})).expect("read empty file"),
            ""
        );
    }

    #[test]
    fn write_file_enforces_size_limit_without_leaking_or_touching_the_workspace() {
        let (_dir, workspace) = prepared_workspace();
        let marker = "WRITE-SECRET-MARKER";
        let oversized = format!("{marker}{}", "x".repeat(WRITE_FILE_MAX_BYTES));
        let error = call_write(
            &workspace,
            json!({"path": "nested/too-big.txt", "content": oversized}),
        )
        .expect_err("oversized content must be rejected");
        assert!(error.message.contains("too large"), "{}", error.message);
        assert!(
            error.message.contains(&WRITE_FILE_MAX_BYTES.to_string()),
            "{}",
            error.message
        );
        assert!(!error.message.contains(marker), "{}", error.message);
        assert!(!workspace.root().join("nested").exists());

        let exact = "a".repeat(WRITE_FILE_MAX_BYTES);
        call_write(&workspace, json!({"path": "exact.txt", "content": exact}))
            .expect("write exact-size content");
        assert_eq!(
            fs::metadata(workspace.root().join("exact.txt"))
                .unwrap()
                .len(),
            WRITE_FILE_MAX_BYTES as u64
        );

        let multibyte = "é".repeat(WRITE_FILE_MAX_BYTES / 2 + 1);
        let error = call_write(
            &workspace,
            json!({"path": "multibyte.txt", "content": multibyte}),
        )
        .expect_err("multi-byte content over the byte limit must be rejected");
        assert!(error.message.contains("too large"), "{}", error.message);
        assert!(!workspace.root().join("multibyte.txt").exists());
    }

    #[test]
    fn list_files_enforces_depth_count_and_result_byte_limits() {
        let (_dir, workspace) = prepared_workspace();
        fs::create_dir_all(workspace.root().join("a/b/c/d")).expect("create deep tree");
        fs::write(workspace.root().join("a/b/c/d/deep.txt"), "deep").expect("write deep file");
        fs::write(workspace.root().join("root.txt"), "root").expect("write root file");

        let shallow: Value =
            serde_json::from_str(&call_list(&workspace, json!({"depth": 1})).unwrap()).unwrap();
        let names: Vec<&str> = shallow["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["a", "root.txt"]);
        assert_eq!(shallow["truncated"].as_bool(), Some(false));

        let deep_listing: Value =
            serde_json::from_str(&call_list(&workspace, json!({"depth": 3})).unwrap()).unwrap();
        let paths: Vec<&str> = deep_listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"a"));
        assert!(paths.contains(&"a/b"));
        assert!(paths.contains(&"a/b/c"));
        assert!(!paths.contains(&"a/b/c/d"));
        assert!(!paths.contains(&"a/b/c/d/deep.txt"));
        assert_eq!(deep_listing["truncated"].as_bool(), Some(false));

        for arguments in [
            json!({"depth": 0}),
            json!({"depth": 4}),
            json!({"depth": "2"}),
            json!({"depth": -1}),
            json!({"limit": 0}),
            json!({"limit": 501}),
            json!({"limit": -1}),
            json!({"path": 7}),
            json!({"watch": true}),
        ] {
            assert!(
                call_list(&workspace, arguments.clone()).is_err(),
                "invalid list arguments must be rejected: {arguments}"
            );
        }

        let many = workspace.root().join("many");
        fs::create_dir(&many).expect("create many directory");
        for index in 0..10 {
            fs::write(many.join(format!("f{index:02}.txt")), b"").expect("write many file");
        }
        let limited: Value = serde_json::from_str(
            &call_list(&workspace, json!({"path": "many", "limit": 3})).unwrap(),
        )
        .unwrap();
        assert_eq!(limited["entries"].as_array().unwrap().len(), 3);
        assert_eq!(limited["truncated"].as_bool(), Some(true));
        let complete: Value = serde_json::from_str(
            &call_list(&workspace, json!({"path": "many", "limit": 10})).unwrap(),
        )
        .unwrap();
        assert_eq!(complete["entries"].as_array().unwrap().len(), 10);
        assert_eq!(complete["truncated"].as_bool(), Some(false));

        let bytes = workspace.root().join("bytes");
        fs::create_dir(&bytes).expect("create bytes directory");
        for index in 0..300 {
            let name = format!("entry-{index:04}-padding-padding-padding.txt");
            fs::write(bytes.join(name), b"").expect("write bytes file");
        }
        let encoded = call_list(&workspace, json!({"path": "bytes", "limit": 500}))
            .expect("list many long entries");
        assert!(
            encoded.len() <= LIST_MAX_RESULT_BYTES,
            "listing exceeded the result byte limit: {} > {LIST_MAX_RESULT_BYTES}",
            encoded.len()
        );
        let bounded: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(bounded["truncated"].as_bool(), Some(true));
        let entries = bounded["entries"].as_array().unwrap();
        assert!(!entries.is_empty());
        assert!(entries.len() < 300);
        let root_text = workspace.root().to_string_lossy().into_owned();
        assert!(!encoded.contains(&root_text));
    }

    #[test]
    fn search_files_matches_names_and_utf8_content_and_skips_binary_files() {
        let (_dir, workspace) = prepared_workspace();
        fs::create_dir_all(workspace.root().join("src")).expect("create src");
        fs::create_dir_all(workspace.root().join("notes")).expect("create notes");
        fs::write(
            workspace.root().join("src/main.rs"),
            "fn main() {\n    let Needle = \"猫\";\n}\n",
        )
        .expect("write rust source");
        fs::write(
            workspace.root().join("notes/needle-notes.txt"),
            "nothing here\n",
        )
        .expect("write name-only match");
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice("héllo needle\n".as_bytes());
        fs::write(workspace.root().join("bom.txt"), bom).expect("write utf-8 bom file");
        fs::write(workspace.root().join("binary.dat"), b"needle\0hidden")
            .expect("write binary file");
        fs::write(workspace.root().join("invalid-utf8.txt"), b"needle\xff")
            .expect("write invalid utf-8 file");

        let encoded =
            call_search(&workspace, json!({"query": "needle"})).expect("search files and contents");
        let results: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(results["query"], "needle");
        assert_eq!(results["path"], ".");
        assert_eq!(results["case_sensitive"], false);
        assert_eq!(results["truncated"], false);
        assert_eq!(results["files_scanned"], 5);
        let matches = results["matches"].as_array().expect("matches array");
        let name = matches
            .iter()
            .find(|item| item["kind"] == "name" && item["path"] == "notes/needle-notes.txt")
            .expect("file name match");
        assert!(name.get("line").is_none());
        assert!(name.get("text").is_none());
        let source = matches
            .iter()
            .find(|item| item["kind"] == "content" && item["path"] == "src/main.rs")
            .expect("case-insensitive content match");
        assert_eq!(source["line"], 2);
        assert!(source["text"].as_str().unwrap().contains("let Needle"));
        let bom_match = matches
            .iter()
            .find(|item| item["path"] == "bom.txt")
            .expect("utf-8 bom content match");
        assert_eq!(bom_match["text"], "héllo needle");
        assert!(!encoded.contains("hidden"), "binary file must be skipped");
        assert!(
            !encoded.contains("invalid-utf8.txt"),
            "invalid utf-8 file must be skipped"
        );
        assert!(!encoded.contains(&workspace.root().to_string_lossy().into_owned()));

        let case_sensitive: Value = serde_json::from_str(
            &call_search(
                &workspace,
                json!({"query": "Needle", "case_sensitive": true}),
            )
            .unwrap(),
        )
        .unwrap();
        let matches = case_sensitive["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1, "{case_sensitive}");
        assert_eq!(matches[0]["path"], "src/main.rs");

        let single_file: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "猫", "path": "src/main.rs"})).unwrap(),
        )
        .unwrap();
        assert_eq!(single_file["path"], "src/main.rs");
        assert_eq!(single_file["matches"].as_array().unwrap().len(), 1);
        assert_eq!(single_file["matches"][0]["line"], 2);

        let error = call_search(&workspace, json!({"query": "x", "path": "missing"}))
            .expect_err("missing search root must fail");
        assert!(error.message.contains("not found"), "{}", error.message);
        let error = call_search(&workspace, json!({"query": ""}))
            .expect_err("empty query must be rejected");
        assert!(error.message.contains("query"), "{}", error.message);
        let error = call_search(&workspace, json!({"query": "x\ny"}))
            .expect_err("multiline query must be rejected");
        assert!(error.message.contains("line breaks"), "{}", error.message);
    }

    #[test]
    fn search_files_enforces_depth_count_file_and_result_limits() {
        let (_dir, workspace) = prepared_workspace();
        fs::create_dir_all(workspace.root().join("deep/a")).expect("create deep tree");
        fs::write(workspace.root().join("deep/a/deep.txt"), "deep-marker\n")
            .expect("write deep file");

        let shallow: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "deep-marker", "depth": 0})).unwrap(),
        )
        .unwrap();
        assert!(shallow["matches"].as_array().unwrap().is_empty());
        let deep: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "deep-marker", "depth": 2})).unwrap(),
        )
        .unwrap();
        assert_eq!(deep["matches"].as_array().unwrap().len(), 1);
        assert_eq!(deep["matches"][0]["path"], "deep/a/deep.txt");

        for index in 0..3 {
            fs::write(
                workspace.root().join(format!("m{index}.txt")),
                "count-marker\n",
            )
            .expect("write count match");
        }
        let limited: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "count-marker", "limit": 1})).unwrap(),
        )
        .unwrap();
        assert_eq!(limited["matches"].as_array().unwrap().len(), 1);
        assert_eq!(limited["truncated"], true);
        let complete: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "count-marker", "limit": 3})).unwrap(),
        )
        .unwrap();
        assert_eq!(complete["matches"].as_array().unwrap().len(), 3);
        assert_eq!(complete["truncated"], false);

        let oversized = format!("oversize-marker{}", "x".repeat(SEARCH_MAX_FILE_BYTES));
        fs::write(workspace.root().join("too-big.txt"), oversized)
            .expect("write oversized search file");
        let results: Value = serde_json::from_str(
            &call_search(&workspace, json!({"query": "oversize-marker"})).unwrap(),
        )
        .unwrap();
        assert!(
            results["matches"].as_array().unwrap().is_empty(),
            "oversized files must be skipped: {results}"
        );

        let result_dir = workspace.root().join("results");
        fs::create_dir(&result_dir).expect("create results dir");
        let long_line = format!("result-marker {}", "x".repeat(600));
        for index in 0..60 {
            fs::write(
                result_dir.join(format!("result-{index:02}.txt")),
                format!("{long_line}\n"),
            )
            .expect("write result file");
        }
        let encoded = call_search(
            &workspace,
            json!({"query": "result-marker", "limit": SEARCH_MAX_LIMIT}),
        )
        .expect("bounded search result");
        assert!(
            encoded.len() <= SEARCH_MAX_RESULT_BYTES,
            "search result exceeded byte cap: {} > {SEARCH_MAX_RESULT_BYTES}",
            encoded.len()
        );
        let bounded: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(bounded["truncated"], true);
        let matches = bounded["matches"].as_array().unwrap();
        assert!(!matches.is_empty());
        assert!(matches.len() < 60);
        for item in matches {
            let text = item["text"].as_str().unwrap();
            assert!(text.len() <= SEARCH_MAX_LINE_BYTES, "{text}");
            assert!(text.ends_with("..."), "{text}");
        }
        assert!(!encoded.contains(&workspace.root().to_string_lossy().into_owned()));
    }

    #[test]
    fn edit_file_replaces_unique_text_atomically_and_preserves_line_endings_and_bom() {
        let (_dir, workspace) = prepared_workspace();
        let original = "\u{feff}alpha\r\n世界\r\n";
        fs::write(workspace.root().join("note.txt"), original).expect("write crlf bom file");
        let result: Value = serde_json::from_str(
            &call_edit(
                &workspace,
                json!({"path": "note.txt", "old_text": "世界", "new_text": "猫\n朋友"}),
            )
            .expect("edit crlf file"),
        )
        .expect("edit result json");
        let expected = "\u{feff}alpha\r\n猫\r\n朋友\r\n";
        assert_eq!(result["path"], "note.txt");
        assert_eq!(result["bytes"].as_u64(), Some(expected.len() as u64));
        assert_eq!(result["replacements"], 1);
        assert_eq!(result["line"], 2);
        assert_eq!(result["newline"], "crlf");
        assert_eq!(
            fs::read_to_string(workspace.root().join("note.txt")).unwrap(),
            expected
        );
        let siblings: Vec<_> = fs::read_dir(workspace.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(siblings, vec![OsString::from("note.txt")]);

        fs::write(workspace.root().join("lf.txt"), "héllo\nworld\n").expect("write lf file");
        let result: Value = serde_json::from_str(
            &call_edit(
                &workspace,
                json!({"path": "lf.txt", "old_text": "world", "new_text": "猫"}),
            )
            .expect("edit lf file"),
        )
        .unwrap();
        assert_eq!(result["line"], 2);
        assert_eq!(result["newline"], "lf");
        assert_eq!(
            fs::read_to_string(workspace.root().join("lf.txt")).unwrap(),
            "héllo\n猫\n"
        );
        let deleted: Value = serde_json::from_str(
            &call_edit(
                &workspace,
                json!({"path": "lf.txt", "old_text": "猫", "new_text": ""}),
            )
            .expect("delete matched text"),
        )
        .unwrap();
        assert_eq!(deleted["bytes"].as_u64(), Some("héllo\n\n".len() as u64));
        assert_eq!(
            fs::read_to_string(workspace.root().join("lf.txt")).unwrap(),
            "héllo\n\n"
        );
    }

    #[test]
    fn edit_file_rejects_missing_ambiguous_binary_and_oversized_edits_without_changes() {
        let (_dir, workspace) = prepared_workspace();
        fs::write(workspace.root().join("dup.txt"), "foo foo\n").expect("write duplicate file");
        let error = call_edit(
            &workspace,
            json!({"path": "dup.txt", "old_text": "foo", "new_text": "bar"}),
        )
        .expect_err("ambiguous replacement must fail");
        assert!(error.message.contains("2 times"), "{}", error.message);
        assert!(error.message.contains("unique"), "{}", error.message);
        assert_eq!(
            fs::read_to_string(workspace.root().join("dup.txt")).unwrap(),
            "foo foo\n"
        );

        let error = call_edit(
            &workspace,
            json!({"path": "dup.txt", "old_text": "missing", "new_text": "bar"}),
        )
        .expect_err("missing replacement must fail");
        assert!(error.message.contains("not found"), "{}", error.message);
        let error = call_edit(
            &workspace,
            json!({"path": "missing.txt", "old_text": "x", "new_text": "y"}),
        )
        .expect_err("missing file must fail");
        assert!(error.message.contains("not found"), "{}", error.message);

        fs::write(workspace.root().join("binary.dat"), b"abc\0def").expect("write binary");
        let error = call_edit(
            &workspace,
            json!({"path": "binary.dat", "old_text": "abc", "new_text": "x"}),
        )
        .expect_err("binary edit must fail");
        assert!(error.message.contains("binary"), "{}", error.message);
        assert_eq!(
            fs::read(workspace.root().join("binary.dat")).unwrap(),
            b"abc\0def"
        );

        fs::write(workspace.root().join("invalid-utf8.txt"), [b'a', 0xff])
            .expect("write invalid utf-8");
        let error = call_edit(
            &workspace,
            json!({"path": "invalid-utf8.txt", "old_text": "a", "new_text": "b"}),
        )
        .expect_err("invalid utf-8 edit must fail");
        assert!(error.message.contains("UTF-8"), "{}", error.message);

        let oversized = format!("{}x", "a".repeat(EDIT_FILE_MAX_BYTES));
        fs::write(workspace.root().join("too-big.txt"), oversized)
            .expect("write oversized edit file");
        let error = call_edit(
            &workspace,
            json!({"path": "too-big.txt", "old_text": "x", "new_text": "y"}),
        )
        .expect_err("oversized edit input must fail");
        assert!(error.message.contains("too large"), "{}", error.message);

        let edge = format!("{}Z", "a".repeat(EDIT_FILE_MAX_BYTES - 1));
        fs::write(workspace.root().join("edge.txt"), &edge).expect("write edge-size file");
        let error = call_edit(
            &workspace,
            json!({"path": "edge.txt", "old_text": "Z", "new_text": "ZZ"}),
        )
        .expect_err("oversized edit output must fail");
        assert!(
            error.message.contains("resulting content"),
            "{}",
            error.message
        );
        assert_eq!(
            fs::read_to_string(workspace.root().join("edge.txt")).unwrap(),
            edge
        );
    }

    #[test]
    fn tool_definitions_are_minimal_strict_and_documented() {
        let (_dir, workspace) = prepared_workspace();
        let registry = tool_registry(Arc::clone(&workspace));
        let definitions = registry.definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                EDIT_FILE_TOOL,
                LIST_FILES_TOOL,
                READ_FILE_TOOL,
                SEARCH_FILES_TOOL,
                WRITE_FILE_TOOL
            ]
        );
        for definition in &definitions {
            assert!(!definition.description.trim().is_empty());
            assert_eq!(definition.parameters["type"], "object");
            assert_eq!(definition.parameters["additionalProperties"], false);
            assert!(definition.parameters["properties"].is_object());
        }
        assert!(
            definitions
                .iter()
                .find(|definition| definition.name == WRITE_FILE_TOOL)
                .expect("write_file definition")
                .description
                .contains("approval")
        );
        for name in [EDIT_FILE_TOOL, SEARCH_FILES_TOOL] {
            let definition = definitions
                .iter()
                .find(|definition| definition.name == name)
                .expect("new workspace tool definition");
            assert!(!definition.description.trim().is_empty());
            assert_eq!(definition.parameters["additionalProperties"], false);
        }
        assert!(
            definitions
                .iter()
                .find(|definition| definition.name == EDIT_FILE_TOOL)
                .expect("edit_file definition")
                .description
                .contains("approval")
        );
    }

    #[test]
    fn rejects_unknown_missing_and_mistyped_arguments() {
        let (_dir, workspace) = prepared_workspace();
        for arguments in [
            json!({"path": "a.txt", "extra": true}),
            json!({"path": 1}),
            json!({}),
        ] {
            assert!(
                call_read(&workspace, arguments.clone()).is_err(),
                "invalid read arguments must be rejected: {arguments}"
            );
        }
        for arguments in [
            json!({"path": "a.txt", "content": "x", "extra": true}),
            json!({"path": "a.txt"}),
            json!({"path": "a.txt", "content": 7}),
            json!({"content": "x"}),
            json!({"path": "", "content": "x"}),
        ] {
            assert!(
                call_write(&workspace, arguments.clone()).is_err(),
                "invalid write arguments must be rejected: {arguments}"
            );
        }
        assert!(call_list(&workspace, json!({"path": ".", "extra": true})).is_err());
        assert!(call_list(&workspace, json!({"path": "x", "depth": 2.0})).is_err());
        assert!(call_list(&workspace, json!({"path": ""})).is_err());
        assert!(call_list(&workspace, json!({"depth": 1})).is_ok());
        for arguments in [
            json!({"query": 7}),
            json!({}),
            json!({"query": "x", "extra": true}),
            json!({"query": "x", "path": ""}),
            json!({"query": "x", "path": 7}),
            json!({"query": "x", "depth": -1}),
            json!({"query": "x", "depth": 17}),
            json!({"query": "x", "depth": "1"}),
            json!({"query": "x", "limit": 0}),
            json!({"query": "x", "limit": 201}),
            json!({"query": "x", "case_sensitive": "yes"}),
            json!({"query": "x".repeat(SEARCH_MAX_QUERY_BYTES + 1)}),
        ] {
            assert!(
                call_search(&workspace, arguments.clone()).is_err(),
                "invalid search arguments must be rejected: {arguments}"
            );
        }
        for arguments in [
            json!({"path": "a.txt", "old_text": "a"}),
            json!({"path": "a.txt", "old_text": "a", "new_text": "b", "extra": true}),
            json!({"path": "a.txt", "old_text": "", "new_text": "b"}),
            json!({"path": "a.txt", "old_text": 1, "new_text": "b"}),
            json!({"path": "", "old_text": "a", "new_text": "b"}),
            json!({"path": 7, "old_text": "a", "new_text": "b"}),
        ] {
            assert!(
                call_edit(&workspace, arguments.clone()).is_err(),
                "invalid edit arguments must be rejected: {arguments}"
            );
        }
        assert!(
            !workspace.root().join("a.txt").exists(),
            "rejected arguments must not write files"
        );
    }

    struct RecordingGate {
        decision: ApprovalDecision,
        calls: AtomicUsize,
    }

    impl RecordingGate {
        fn new(decision: ApprovalDecision) -> Arc<Self> {
            Arc::new(Self {
                decision,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ApprovalGate for RecordingGate {
        fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let approval =
                ToolApproval::with_decision(request.session_id, request.call.id, self.decision);
            Box::pin(async move { Ok(approval) })
        }
    }

    fn tool_call_step(call: ToolCall) -> MockStep {
        Ok(vec![
            ProviderEvent::ToolCall(call),
            ProviderEvent::Finished {
                finish_reason: Some("tool_calls".to_owned()),
                usage: Usage::default(),
            },
        ])
    }

    fn finish_step() -> MockStep {
        Ok(vec![ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage::default(),
        }])
    }

    fn turn_request() -> TurnRequest {
        TurnRequest {
            session_id: "session-workspace".to_owned(),
            turn_id: "turn-workspace".to_owned(),
            messages: vec![ProviderMessage::User("use the workspace tools".to_owned())],
        }
    }

    async fn run_script(
        workspace: &Arc<Workspace>,
        steps: Vec<MockStep>,
        gate: Arc<dyn ApprovalGate>,
    ) -> (TurnOutcome, Vec<RunEvent>) {
        let provider = Arc::new(MockProvider::new(steps));
        let runtime = AgentRuntime::new(provider, tool_registry(Arc::clone(workspace)), gate);
        let (events_tx, mut events_rx) = mpsc::channel(64);
        let cancel = CancelHandle::new();
        let outcome = runtime
            .run_turn(turn_request(), &events_tx, &cancel)
            .await
            .expect("turn returns an outcome");
        let mut events = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        (outcome, events)
    }

    fn tool_results(outcome: &TurnOutcome) -> Vec<(&str, &str, bool)> {
        outcome
            .messages
            .iter()
            .filter_map(|message| match message {
                ProviderMessage::Tool {
                    tool_call_id,
                    content,
                    is_error,
                } => Some((tool_call_id.as_str(), content.as_str(), *is_error)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn write_file_without_approval_never_executes() {
        let (_dir, workspace) = prepared_workspace();
        let gate = RecordingGate::new(ApprovalDecision::Reject);
        let gate_dyn: Arc<dyn ApprovalGate> = gate.clone();
        let (outcome, events) = run_script(
            &workspace,
            vec![
                tool_call_step(ToolCall::new(
                    "call-write",
                    WRITE_FILE_TOOL,
                    r#"{"path":"guarded/nested.txt","content":"must not be written"}"#,
                )),
                finish_step(),
            ],
            gate_dyn,
        )
        .await;

        assert_eq!(gate.calls(), 1, "write_file must ask for approval once");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.r#type == EventType::Approval)
                .count(),
            1
        );
        assert_eq!(outcome.status, TurnStatus::Completed);
        assert!(
            !workspace.root().join("guarded").exists(),
            "unapproved write_file must not create directories or files"
        );
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].2,
            "rejected tool result must be marked as an error"
        );
        assert!(results[0].1.contains("denied by user"), "{}", results[0].1);
        assert!(!results[0].1.contains("must not be written"));
    }

    #[tokio::test]
    async fn write_file_writes_atomically_after_approval() {
        let (_dir, workspace) = prepared_workspace();
        let gate = RecordingGate::new(ApprovalDecision::Approve);
        let gate_dyn: Arc<dyn ApprovalGate> = gate.clone();
        let (outcome, events) = run_script(
            &workspace,
            vec![
                tool_call_step(ToolCall::new(
                    "call-write",
                    WRITE_FILE_TOOL,
                    r#"{"path":"approved/nested/note.txt","content":"approved content"}"#,
                )),
                finish_step(),
            ],
            gate_dyn,
        )
        .await;

        assert_eq!(gate.calls(), 1, "write_file must ask for approval once");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.r#type == EventType::Approval)
                .count(),
            1
        );
        assert_eq!(outcome.status, TurnStatus::Completed);
        let target = workspace.root().join("approved/nested/note.txt");
        assert_eq!(fs::read_to_string(&target).unwrap(), "approved content");
        let siblings: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(siblings, vec![OsString::from("note.txt")]);
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 1);
        assert!(!results[0].2, "approved tool result must not be an error");
        assert!(results[0].1.contains("approved/nested/note.txt"));
    }

    #[tokio::test]
    async fn read_file_and_list_files_do_not_require_approval() {
        let (_dir, workspace) = prepared_workspace();
        fs::write(workspace.root().join("plain.txt"), "hello from workspace")
            .expect("seed workspace file");
        let gate = RecordingGate::new(ApprovalDecision::Reject);
        let gate_dyn: Arc<dyn ApprovalGate> = gate.clone();
        let (outcome, events) = run_script(
            &workspace,
            vec![
                Ok(vec![
                    ProviderEvent::ToolCall(ToolCall::new(
                        "call-read",
                        READ_FILE_TOOL,
                        r#"{"path":"plain.txt"}"#,
                    )),
                    ProviderEvent::ToolCall(ToolCall::new(
                        "call-list",
                        LIST_FILES_TOOL,
                        r#"{"path":".","depth":2}"#,
                    )),
                    ProviderEvent::Finished {
                        finish_reason: Some("tool_calls".to_owned()),
                        usage: Usage::default(),
                    },
                ]),
                finish_step(),
            ],
            gate_dyn,
        )
        .await;

        assert_eq!(gate.calls(), 0, "read-only tools must not ask for approval");
        assert!(
            events
                .iter()
                .all(|event| event.r#type != EventType::Approval),
            "no approval event may be emitted for read-only tools"
        );
        assert_eq!(outcome.status, TurnStatus::Completed);
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 2);
        let read = results
            .iter()
            .find(|result| result.0 == "call-read")
            .expect("read result");
        assert!(!read.2);
        assert_eq!(read.1, "hello from workspace");
        let list = results
            .iter()
            .find(|result| result.0 == "call-list")
            .expect("list result");
        assert!(!list.2);
        assert!(list.1.contains("\"name\":\"plain.txt\""), "{}", list.1);
        assert!(
            !list
                .1
                .contains(&workspace.root().to_string_lossy().into_owned()),
            "list result must not contain the absolute workspace path: {}",
            list.1
        );
    }

    #[tokio::test]
    async fn edit_file_requires_approval_and_honors_denial_and_approval() {
        let (_dir, workspace) = prepared_workspace();
        fs::write(workspace.root().join("note.txt"), "before\n").expect("seed note");

        let reject_gate = RecordingGate::new(ApprovalDecision::Reject);
        let reject_dyn: Arc<dyn ApprovalGate> = reject_gate.clone();
        let (outcome, events) = run_script(
            &workspace,
            vec![
                tool_call_step(ToolCall::new(
                    "call-edit-reject",
                    EDIT_FILE_TOOL,
                    r#"{"path":"note.txt","old_text":"before","new_text":"after"}"#,
                )),
                finish_step(),
            ],
            reject_dyn,
        )
        .await;
        assert_eq!(reject_gate.calls(), 1, "edit_file must ask for approval");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.r#type == EventType::Approval)
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(workspace.root().join("note.txt")).unwrap(),
            "before\n"
        );
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 1);
        assert!(results[0].2, "denied edit must return an error result");
        assert!(results[0].1.contains("denied by user"), "{}", results[0].1);

        let approve_gate = RecordingGate::new(ApprovalDecision::Approve);
        let approve_dyn: Arc<dyn ApprovalGate> = approve_gate.clone();
        let (outcome, events) = run_script(
            &workspace,
            vec![
                tool_call_step(ToolCall::new(
                    "call-edit-approve",
                    EDIT_FILE_TOOL,
                    r#"{"path":"note.txt","old_text":"before","new_text":"after"}"#,
                )),
                finish_step(),
            ],
            approve_dyn,
        )
        .await;
        assert_eq!(approve_gate.calls(), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.r#type == EventType::Approval)
                .count(),
            1
        );
        assert_eq!(outcome.status, TurnStatus::Completed);
        assert_eq!(
            fs::read_to_string(workspace.root().join("note.txt")).unwrap(),
            "after\n"
        );
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 1);
        assert!(!results[0].2, "approved edit must succeed");
        let encoded: Value = serde_json::from_str(results[0].1).unwrap();
        assert_eq!(encoded["path"], "note.txt");
        assert_eq!(encoded["replacements"], 1);
        assert_eq!(encoded["newline"], "lf");
    }

    #[tokio::test]
    async fn invalid_tool_call_json_is_reported_without_side_effects() {
        let (_dir, workspace) = prepared_workspace();
        fs::write(workspace.root().join("note.txt"), "before\n").expect("seed note");
        let gate = RecordingGate::new(ApprovalDecision::Approve);
        let gate_dyn: Arc<dyn ApprovalGate> = gate.clone();
        let (outcome, _events) = run_script(
            &workspace,
            vec![
                tool_call_step(ToolCall::new(
                    "call-invalid-json",
                    EDIT_FILE_TOOL,
                    r#"{"path":"note.txt","old_text":"before","new_text":"after""#,
                )),
                finish_step(),
            ],
            gate_dyn,
        )
        .await;
        assert_eq!(
            gate.calls(),
            0,
            "invalid JSON must be rejected before requesting approval"
        );
        assert_eq!(outcome.status, TurnStatus::Completed);
        let results = tool_results(&outcome);
        assert_eq!(results.len(), 1);
        assert!(results[0].2);
        assert!(results[0].1.contains("not valid JSON"), "{}", results[0].1);
        assert_eq!(
            fs::read_to_string(workspace.root().join("note.txt")).unwrap(),
            "before\n"
        );
    }

    #[test]
    fn workspace_resolution_uses_env_override_or_data_dir_default() {
        let dir = tempdir().expect("create temp dir");
        let data_dir = dir.path().join("data");
        let default_root = resolve_workspace_path(&data_dir, None).expect("resolve default");
        assert_eq!(default_root, data_dir.join(WORKSPACE_DIR_NAME));
        assert!(
            !data_dir.exists(),
            "resolving must not create directories as a side effect"
        );

        let custom = dir.path().join("custom-workspace");
        let env_value = custom.as_os_str();
        assert_eq!(
            resolve_workspace_path(&data_dir, Some(env_value)).expect("resolve override"),
            custom
        );
        let workspace = prepare_workspace(&data_dir, Some(env_value)).expect("prepare override");
        assert_eq!(workspace.root(), fs::canonicalize(&custom).unwrap());
        assert!(workspace.root().is_dir());
        assert!(
            !data_dir.exists(),
            "the default workspace must not be created when the override is used"
        );

        let blank = prepare_workspace(&data_dir, Some(OsStr::new("   ")))
            .expect("blank environment value falls back to the default");
        assert_eq!(
            blank.root(),
            fs::canonicalize(data_dir.join(WORKSPACE_DIR_NAME)).unwrap()
        );
        assert!(data_dir.join(WORKSPACE_DIR_NAME).is_dir());

        let again = prepare_workspace(&data_dir, None).expect("preparing twice is idempotent");
        assert_eq!(again.root(), blank.root());
    }

    #[test]
    fn workspace_initialization_fails_closed_without_leaking_paths_or_contents() {
        let dir = tempdir().expect("create temp dir");
        let data_dir = dir.path().join("data");

        let error = prepare_workspace(&data_dir, Some(OsStr::new("relative-workspace")))
            .expect_err("a relative workspace override must be rejected");
        assert!(error.to_string().contains("absolute"), "{error}");
        assert!(!data_dir.join("relative-workspace").exists());

        let filesystem_root = std::env::temp_dir()
            .ancestors()
            .last()
            .expect("temp dir has a filesystem root")
            .to_path_buf();
        let error = prepare_workspace(&data_dir, Some(filesystem_root.as_os_str()))
            .expect_err("a filesystem root must be rejected as a workspace");
        assert!(error.to_string().contains("filesystem root"), "{error}");

        assert!(matches!(
            prepare_workspace(Path::new(""), None),
            Err(WorkspaceError::EmptyDataDir)
        ));

        // 默认位置被文件占用：返回原因，不覆盖、不启用工具；错误不含文件内容或绝对路径。
        fs::create_dir_all(&data_dir).expect("create data directory");
        let blocker = data_dir.join(WORKSPACE_DIR_NAME);
        fs::write(&blocker, b"BLOCKER-SECRET-CONTENT").expect("write blocking file");
        let error = prepare_workspace(&data_dir, None).expect_err("blocked workspace must fail");
        assert!(matches!(error, WorkspaceError::NotADirectory));
        let text = error.to_string();
        assert!(!text.contains("BLOCKER-SECRET-CONTENT"), "{text}");
        assert!(
            !text.contains(&data_dir.to_string_lossy().into_owned()),
            "{text}"
        );
        assert_eq!(fs::read(&blocker).unwrap(), b"BLOCKER-SECRET-CONTENT");

        let override_is_file = dir.path().join("not-a-directory");
        fs::write(&override_is_file, b"x").expect("write file override target");
        let error = prepare_workspace(&data_dir, Some(override_is_file.as_os_str()))
            .expect_err("an override pointing at a file must fail");
        assert!(matches!(error, WorkspaceError::NotADirectory));
        assert!(override_is_file.is_file());
    }

    #[test]
    fn open_existing_validates_without_creating_and_canonicalizes() {
        let dir = tempdir().expect("create temp dir");

        let missing = dir.path().join("missing-workspace");
        let error = Workspace::open_existing(&missing).expect_err("missing directory must fail");
        assert!(matches!(error, WorkspaceError::NotFound), "{error:?}");
        assert!(
            !missing.exists(),
            "opening an existing workspace must not create the directory"
        );

        let file = dir.path().join("workspace-file");
        fs::write(&file, b"FILE-SECRET-CONTENT").expect("write file");
        let error = Workspace::open_existing(&file).expect_err("file must not be a workspace");
        assert!(matches!(error, WorkspaceError::NotADirectory), "{error:?}");
        let text = error.to_string();
        assert!(!text.contains("FILE-SECRET-CONTENT"), "{text}");
        assert!(
            !text.contains(&dir.path().to_string_lossy().into_owned()),
            "{text}"
        );
        assert!(file.is_file());

        let filesystem_root = std::env::temp_dir()
            .ancestors()
            .last()
            .expect("temp dir has a filesystem root")
            .to_path_buf();
        let error = Workspace::open_existing(&filesystem_root)
            .expect_err("a filesystem root must be rejected as a workspace");
        assert!(matches!(error, WorkspaceError::FilesystemRoot), "{error:?}");

        assert!(matches!(
            Workspace::open_existing(Path::new("")),
            Err(WorkspaceError::EmptyDataDir)
        ));

        let existing = dir.path().join("existing-workspace");
        fs::create_dir(&existing).expect("create existing workspace");
        let workspace = Workspace::open_existing(&existing.join(".")).expect("open existing dir");
        assert_eq!(workspace.root(), fs::canonicalize(&existing).unwrap());
        assert!(workspace.root().is_absolute());
        assert!(
            !dir.path().join("workspace").exists(),
            "opening an explicit directory must not create a default workspace"
        );
    }

    #[test]
    fn public_workspace_api_lists_and_reads_without_host_paths() {
        let (_dir, workspace) = prepared_workspace();
        fs::create_dir(workspace.root().join("src")).expect("create src");
        fs::write(
            workspace.root().join("src").join("main.rs"),
            "fn main() {}\n",
        )
        .expect("write nested file");
        fs::write(workspace.root().join("README.md"), "# Chiron\n").expect("write readme");

        let listing = workspace.list_entries(".", 1, 100).expect("list root");
        assert_eq!(listing.path, ".");
        assert_eq!(listing.depth, 1);
        assert_eq!(listing.limit, 100);
        assert!(!listing.truncated);
        assert_eq!(
            listing
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["README.md", "src"],
            "entries are sorted by name"
        );
        assert_eq!(listing.entries[0].kind, WorkspaceEntryKind::File);
        assert_eq!(listing.entries[0].size, Some(9));
        assert_eq!(listing.entries[1].kind, WorkspaceEntryKind::Directory);
        assert_eq!(listing.entries[1].size, None);
        assert_eq!(listing.entries[1].path, "src");

        let nested = workspace.list_entries("src", 1, 10).expect("list src");
        assert_eq!(nested.path, "src");
        assert_eq!(nested.entries[0].path, "src/main.rs");
        let deeper = workspace.list_entries(".", 2, 100).expect("list depth 2");
        assert!(
            deeper
                .entries
                .iter()
                .any(|entry| entry.path == "src/main.rs")
        );

        let file = workspace
            .read_text_file("src/main.rs")
            .expect("read nested file");
        assert_eq!(file.path, "src/main.rs");
        assert_eq!(file.content, "fn main() {}\n");
        assert_eq!(file.bytes, file.content.len());
        assert_eq!(file.limit, READ_FILE_MAX_BYTES);

        let encoded = serde_json::to_string(&listing).expect("serialize listing");
        assert!(encoded.contains(r#""type":"directory""#));
        assert!(encoded.contains(r#""type":"file""#));
        let host_root = workspace.root().to_string_lossy().into_owned();
        assert!(!encoded.contains(&host_root));
        assert!(!file.path.contains(&host_root));
    }

    #[test]
    fn public_workspace_api_classifies_failures() {
        let (dir, workspace) = prepared_workspace();
        let absolute = dir
            .path()
            .join("outside.txt")
            .to_string_lossy()
            .into_owned();
        assert!(matches!(
            workspace.list_entries("", 1, 10),
            Err(WorkspaceAccessError::InvalidPath(_))
        ));
        assert!(matches!(
            workspace.read_text_file(""),
            Err(WorkspaceAccessError::InvalidPath(_))
        ));
        for (depth, limit) in [
            (0, 10),
            (LIST_MAX_DEPTH + 1, 10),
            (1, 0),
            (1, LIST_MAX_LIMIT + 1),
        ] {
            assert!(
                matches!(
                    workspace.list_entries(".", depth, limit),
                    Err(WorkspaceAccessError::InvalidArgument(_))
                ),
                "depth={depth} limit={limit} must be rejected"
            );
        }
        for bad in ["../", "..", "/", "a\0b", "sub/../../x", absolute.as_str()] {
            assert!(
                matches!(
                    workspace.list_entries(bad, 1, 10),
                    Err(WorkspaceAccessError::InvalidPath(_))
                ),
                "listing {bad:?} must be rejected"
            );
            assert!(
                matches!(
                    workspace.read_text_file(bad),
                    Err(WorkspaceAccessError::InvalidPath(_))
                ),
                "reading {bad:?} must be rejected"
            );
        }

        assert!(matches!(
            workspace.read_text_file("missing.txt"),
            Err(WorkspaceAccessError::NotFound(_))
        ));
        assert!(matches!(
            workspace.list_entries("missing", 1, 10),
            Err(WorkspaceAccessError::NotFound(_))
        ));

        fs::write(
            workspace.root().join("big.txt"),
            vec![b'a'; READ_FILE_MAX_BYTES + 1],
        )
        .expect("write oversized file");
        assert!(matches!(
            workspace.read_text_file("big.txt"),
            Err(WorkspaceAccessError::TooLarge(_))
        ));
        fs::write(workspace.root().join("binary.dat"), b"a\0b").expect("write binary file");
        assert!(matches!(
            workspace.read_text_file("binary.dat"),
            Err(WorkspaceAccessError::NotText(_))
        ));
        fs::write(workspace.root().join("invalid-utf8.txt"), [0xff, 0xfe])
            .expect("write invalid utf-8 file");
        assert!(matches!(
            workspace.read_text_file("invalid-utf8.txt"),
            Err(WorkspaceAccessError::NotText(_))
        ));
        fs::create_dir(workspace.root().join("notes")).expect("create notes dir");
        assert!(matches!(
            workspace.read_text_file("notes"),
            Err(WorkspaceAccessError::NotText(_))
        ));
        assert!(matches!(
            workspace.list_entries("big.txt", 1, 10),
            Err(WorkspaceAccessError::InvalidPath(_))
        ));

        let host_root = workspace.root().to_string_lossy().into_owned();
        for error in [
            workspace.read_text_file("big.txt").unwrap_err(),
            workspace.read_text_file("../escape.txt").unwrap_err(),
            workspace.read_text_file("binary.dat").unwrap_err(),
        ] {
            assert!(!error.to_string().contains(&host_root), "{error}");
        }
    }

    #[test]
    fn public_workspace_api_does_not_follow_links_out_of_the_root() {
        let dir = tempdir().expect("create temp dir");
        let data_dir = dir.path().join("data");
        let workspace = prepare_workspace(&data_dir, None).expect("prepare temp workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).expect("create outside directory");
        fs::write(outside.join("secret.txt"), "outside-secret").expect("write outside secret");

        let file_link = workspace.root().join("escape-file.txt");
        if create_file_link(&outside.join("secret.txt"), &file_link) {
            assert!(
                matches!(
                    workspace.read_text_file("escape-file.txt"),
                    Err(WorkspaceAccessError::InvalidPath(_))
                ),
                "a file symlink escaping the workspace must be rejected"
            );
        } else {
            eprintln!(
                "skipping public API file-symlink check: creating a symlink requires privileges"
            );
        }

        let dir_link = workspace.root().join("escape-dir");
        if create_dir_link(&outside, &dir_link) {
            assert!(
                matches!(
                    workspace.list_entries("escape-dir", 1, 10),
                    Err(WorkspaceAccessError::InvalidPath(_))
                ),
                "a directory link escaping the workspace must not be listed"
            );
            assert!(
                matches!(
                    workspace.read_text_file("escape-dir/secret.txt"),
                    Err(WorkspaceAccessError::InvalidPath(_))
                ),
                "files behind an escaping directory link must not be readable"
            );
        }

        let listing = workspace.list_entries(".", 3, 100).expect("list root");
        if file_link.symlink_metadata().is_ok() {
            let link_entry = listing
                .entries
                .iter()
                .find(|entry| entry.name == "escape-file.txt")
                .expect("symlink entry must still be listed");
            assert_eq!(link_entry.kind, WorkspaceEntryKind::Symlink);
            assert_eq!(link_entry.size, None);
        }
        assert!(
            !listing
                .entries
                .iter()
                .any(|entry| entry.name == "secret.txt"),
            "listing must never expose files outside the workspace"
        );
    }
}
