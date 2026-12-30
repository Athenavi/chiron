//! 引擎内置的受限工作区工具：`list_files`、`read_file` 与 `write_file`。
//!
//! 桌面与 CLI 共用这一套实现，不复制工具代码。桌面工作区根由 [`prepare_workspace`]
//! 解析并创建：`CHIRON_WORKSPACE_ROOT` 优先，否则为 `<data_dir>/workspace`；CLI 用
//! [`Workspace::open_existing`] 校验用户显式提供的现有目录，不创建默认目录。
//! 所有路径参数都必须是相对路径，先由 `chiron-platform` 的
//! `safe_join` 做词法守卫（拒绝绝对路径、`..`、NUL、Windows 保留名等），再 canonicalize
//! 实际落点并确认仍在已规范化的工作区根内，因此符号链接/目录联接无法把访问带出根目录。
//! 工具输出与错误只包含工作区相对路径，不包含宿主机绝对路径。
//!
//! 这里刻意不提供 shell、网络、删除或任意外部路径工具。`write_file` 在注册时标记为需要
//! 审批，由 engine 的运行时在调用前等待用户决定；`list_files` 与 `read_file` 无需审批。
//!
//! 除三个工具外，[`Workspace::list_entries`] 与 [`Workspace::read_text_file`] 以带类别的
//! [`WorkspaceAccessError`] 暴露同一套受守卫的只读能力，供网关的 `/v1/workspace/*` 路由
//! 使用；两者与工具共享路径守卫、符号链接逃逸检查、大小上限与“不返回宿主机绝对路径”
//! 的约束。

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use chiron_platform::PlatformError;
use chiron_platform::paths::{atomic_write, is_within, safe_join};
use serde::Serialize;
use serde_json::{Map, Value, json};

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

/// `read_file` 允许的最大文件字节数（512 KiB）。
pub const READ_FILE_MAX_BYTES: usize = 512 * 1024;
/// `write_file` 允许的最大内容字节数（256 KiB）。
pub const WRITE_FILE_MAX_BYTES: usize = 256 * 1024;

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
    /// 目标文件或列举结果超过大小上限。
    #[error("{0}")]
    TooLarge(String),
    /// 目标不是可读取的 UTF-8 普通文本文件（二进制、非 UTF-8 或非常规文件）。
    #[error("{0}")]
    NotText(String),
    /// 其他文件系统 I/O 失败。
    #[error("{0}")]
    Io(String),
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

    /// 列举 `rel` 下最多 `depth` 层、`limit` 个条目。
    ///
    /// `rel` 必须是工作区相对路径，根目录用 `"."`；`depth` 必须在
    /// `1..=LIST_MAX_DEPTH`，`limit` 必须在 `1..=LIST_MAX_LIMIT`。与 `list_files` 工具
    /// 共用同一套路径守卫、符号链接逃逸检查与结果大小上限；返回的路径均为工作区相对路径，
    /// 不包含宿主机绝对路径。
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
        let canonical = fs::canonicalize(&target).map_err(|error| io_error("list", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("list", rel, "path"));
        }
        let metadata = fs::metadata(&canonical).map_err(|error| io_error("list", rel, &error))?;
        if !metadata.is_dir() {
            return Err(WorkspaceAccessError::InvalidPath(format!(
                "cannot list '{rel}': not a directory"
            )));
        }
        let mut relative = self.relative_components(&target);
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
    /// `rel` 必须是工作区相对路径。与 `read_file` 工具共用路径守卫与符号链接逃逸检查；
    /// 大于 [`READ_FILE_MAX_BYTES`] 的文件返回 [`WorkspaceAccessError::TooLarge`]，包含
    /// NUL 字节或非 UTF-8 的文件返回 [`WorkspaceAccessError::NotText`]。
    pub fn read_text_file(&self, rel: &str) -> Result<WorkspaceTextFile, WorkspaceAccessError> {
        if rel.is_empty() {
            return Err(WorkspaceAccessError::InvalidPath(
                empty_path_error().message,
            ));
        }
        let target = self.join(rel)?;
        let canonical = fs::canonicalize(&target).map_err(|error| io_error("read", rel, &error))?;
        if !is_within(&self.root, &canonical) {
            return Err(escape_error("read", rel, "path"));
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
            path: display_relative(&self.relative_components(&target)),
            bytes: content.len(),
            limit: READ_FILE_MAX_BYTES,
            content,
        })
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

/// 构造只包含三个工作区工具的注册表；只有 `write_file` 需要审批。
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
        .register(WriteFileTool { workspace }, true)
        .expect("write_file tool name must be unique");
    Arc::new(registry)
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
        _ => error.to_string(),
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
            for error in [&read_error, &list_error, &write_error] {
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
            vec![LIST_FILES_TOOL, READ_FILE_TOOL, WRITE_FILE_TOOL]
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
