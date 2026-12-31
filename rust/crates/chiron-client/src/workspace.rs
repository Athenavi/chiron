//! DTOs and wire helpers for the authenticated workspace tree / preview / edit /
//! search / read-only Git API.
//!
//! The gateway exposes the deployment-configured workspace:
//! `GET /v1/workspace/tree` (directory listing) and `GET /v1/workspace/file` (UTF-8 text
//! preview). `PUT /v1/workspace/file?path=` atomically replaces an existing text file with
//! the JSON body `{"content":"..."}` and returns the file re-read after the write.
//! `GET /v1/workspace/search` searches file names and UTF-8 text literally;
//! `GET /v1/workspace/git/status` and `GET /v1/workspace/git/diff` expose read-only Git
//! state. All paths are workspace-relative; the gateway rejects absolute paths, `..`,
//! symlink escapes, oversized files, and binary/non-UTF-8 content. The client sends paths
//! and queries only as percent-encoded query values; the server is the authority on what
//! is inside the workspace.

use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default maximum depth accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_DEFAULT_DEPTH: u32 = 1;
/// Maximum depth accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_MAX_DEPTH: u32 = 3;
/// Default number of entries accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_DEFAULT_LIMIT: u32 = 100;
/// Maximum number of entries accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_MAX_LIMIT: u32 = 500;
/// Maximum number of content bytes the gateway accepts for one workspace write.
pub const WORKSPACE_WRITE_MAX_BYTES: usize = 256 * 1024;
/// Default number of directory levels searched below the starting path (0 scans only
/// files directly in the starting directory).
pub const WORKSPACE_SEARCH_DEFAULT_DEPTH: u32 = 8;
/// Maximum number of directory levels accepted by the gateway search endpoint.
pub const WORKSPACE_SEARCH_MAX_DEPTH: u32 = 16;
/// Default maximum number of search matches returned by the gateway.
pub const WORKSPACE_SEARCH_DEFAULT_LIMIT: u32 = 50;
/// Maximum number of search matches accepted by the gateway.
pub const WORKSPACE_SEARCH_MAX_LIMIT: u32 = 200;
/// Maximum search query length in bytes accepted by the gateway.
pub const WORKSPACE_SEARCH_MAX_QUERY_BYTES: usize = 1024;
/// Maximum number of regular files one search may attempt to scan.
pub const WORKSPACE_SEARCH_MAX_FILES: usize = 5_000;
/// Maximum number of Git status entries the gateway returns before truncating.
pub const WORKSPACE_GIT_MAX_STATUS_ENTRIES: usize = 500;
/// Maximum number of bytes in a read-only Git diff returned by the gateway.
pub const WORKSPACE_GIT_MAX_DIFF_BYTES: usize = 512 * 1024;

/// Kind of a workspace tree entry, as reported by the gateway.
///
/// Unknown future kinds deserialize to [`WorkspaceEntryKind::Other`] instead of failing the
/// whole listing, so a newer gateway cannot make the page unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceEntryKind {
    /// A directory that can be expanded with another tree request.
    Directory,
    /// A regular file that can be previewed as text.
    File,
    /// A symbolic link or junction; listed but never followed outside the workspace.
    Symlink,
    /// Any other entry, or a kind this client version does not know.
    #[serde(other)]
    Other,
}

/// One entry in a workspace directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    /// Entry name (a single path segment).
    pub name: String,
    /// Path relative to the workspace root, `/`-separated.
    pub path: String,
    /// Entry kind.
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
    /// Size in bytes for regular files; `None` for directories, symlinks, and other entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// One directory listing returned by `GET /v1/workspace/tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTree {
    /// Listed directory path relative to the workspace root; `"."` for the root.
    #[serde(default)]
    pub path: String,
    /// Requested listing depth.
    #[serde(default)]
    pub depth: u32,
    /// Requested entry limit.
    #[serde(default)]
    pub limit: u32,
    /// Entries sorted by name.
    #[serde(default)]
    pub entries: Vec<WorkspaceEntry>,
    /// Whether entries were omitted because of the entry or result-size limit.
    #[serde(default)]
    pub truncated: bool,
}

/// A UTF-8 text file returned by `GET /v1/workspace/file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFile {
    /// File path relative to the workspace root.
    #[serde(default)]
    pub path: String,
    /// File content verbatim.
    #[serde(default)]
    pub content: String,
    /// Number of content bytes read.
    #[serde(default)]
    pub bytes: usize,
    /// Maximum number of bytes the gateway is allowed to return.
    #[serde(default)]
    pub limit: usize,
}

/// Request body for `PUT /v1/workspace/file?path=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceWriteRequest {
    /// Complete replacement content for the existing UTF-8 text file.
    pub content: String,
}

/// Endpoint URL for an atomic workspace text write (`/v1/workspace/file?path=`).
///
/// The relative path is appended as a single percent-encoded query value, so it can neither
/// add path segments nor inject additional query parameters.
pub(crate) fn workspace_write_endpoint(config: &ClientConfig, path: &str) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "file"]);
    url.query_pairs_mut().append_pair("path", path);
    url
}

/// Serialize the JSON body for `PUT /v1/workspace/file`.
pub(crate) fn workspace_write_body(content: &str) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(&WorkspaceWriteRequest {
        content: content.to_owned(),
    })
    .map_err(|_| ClientError::Config("failed to encode the workspace write request".to_owned()))
}

/// Parameters for `GET /v1/workspace/search`.
///
/// `query` is a literal substring (not a regular expression). `path` is workspace-relative
/// and defaults to `"."` (the workspace root). `depth` is `0..=`[`WORKSPACE_SEARCH_MAX_DEPTH`]
/// (`0` scans only the files directly in `path`) and `limit` is
/// `1..=`[`WORKSPACE_SEARCH_MAX_LIMIT`]. The gateway rejects out-of-range values with HTTP
/// 400 `bad_request` and bad paths with 400 `invalid_workspace_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSearchQuery {
    /// Literal substring to search for (non-empty, no NUL or line breaks).
    pub query: String,
    /// Workspace-relative directory or file to start from; `"."` is the workspace root.
    pub path: String,
    /// Traversal depth; `0` scans only files directly in `path`.
    pub depth: u32,
    /// Maximum number of matches to return.
    pub limit: u32,
    /// Whether matching is case-sensitive.
    pub case_sensitive: bool,
}

impl WorkspaceSearchQuery {
    /// Start a query for `query` with the gateway defaults: root path, depth 8, limit 50,
    /// case-insensitive.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            path: ".".to_owned(),
            depth: WORKSPACE_SEARCH_DEFAULT_DEPTH,
            limit: WORKSPACE_SEARCH_DEFAULT_LIMIT,
            case_sensitive: false,
        }
    }

    /// Set the workspace-relative starting path.
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Set the traversal depth.
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// Set the match limit.
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = limit;
        self
    }

    /// Set case sensitivity.
    pub fn case_sensitive(mut self, case_sensitive: bool) -> Self {
        self.case_sensitive = case_sensitive;
        self
    }
}

/// Kind of a workspace search match, as reported by the gateway and engine.
///
/// Unknown kinds are rejected by the response parser instead of being silently downgraded,
/// because a match without a known shape cannot be rendered or opened faithfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceSearchMatchKind {
    /// The file name contains the query. `line` and `text` are absent.
    Name,
    /// One line of the UTF-8 text contains the query. `line` and `text` are present.
    Content,
}

/// One workspace search match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSearchMatch {
    /// Whether the file name or the file content matched.
    pub kind: WorkspaceSearchMatchKind,
    /// Workspace-relative `/`-separated path.
    pub path: String,
    /// 1-based line number for content matches; absent for name matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Clipped line text for content matches; absent for name matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Result of `GET /v1/workspace/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSearchResults {
    /// The literal query, echoed by the gateway.
    pub query: String,
    /// Normalized workspace-relative starting path (`"."` for the root).
    pub path: String,
    /// Effective traversal depth.
    pub depth: u32,
    /// Effective match limit.
    pub limit: u32,
    /// Effective case sensitivity.
    pub case_sensitive: bool,
    /// Matches in scan order; sensitive paths never appear.
    pub matches: Vec<WorkspaceSearchMatch>,
    /// Whether results were cut short by the match, byte, depth or file-scan limit.
    pub truncated: bool,
    /// Number of regular files the search attempted to scan.
    pub files_scanned: usize,
}

/// One entry of read-only Git status (`git status --porcelain=v2 --branch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitStatusEntry {
    /// Two-character porcelain v2 status (for example `.M`, `M.`, `A.` or `??`).
    pub status: String,
    /// Workspace-relative `/`-separated path.
    pub path: String,
    /// Original path for a rename/copy; the gateway currently runs with `--no-renames`,
    /// so this is normally `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_path: Option<String>,
    /// Whether the entry is untracked (`??`).
    pub untracked: bool,
    /// Whether the entry is unmerged/conflicted.
    pub conflicted: bool,
}

/// Result of `GET /v1/workspace/git/status`: read-only repository state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitStatus {
    /// Current branch name; `None` when HEAD is detached or unreadable.
    pub branch: Option<String>,
    /// Commit HEAD points at; `None` in a repository without commits.
    pub head: Option<String>,
    /// Whether HEAD is detached.
    pub detached: bool,
    /// Whether the working tree has no changes (and the entry list was not truncated).
    pub clean: bool,
    /// Changed entries in Git output order.
    pub entries: Vec<WorkspaceGitStatusEntry>,
    /// Whether the entry list was truncated at the gateway's limit.
    pub truncated: bool,
}

/// Result of `GET /v1/workspace/git/diff`: a unified diff and its limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitDiff {
    /// Whether this is the staged diff (index against HEAD) rather than the unstaged diff
    /// (working tree against index).
    pub staged: bool,
    /// Unified diff text; paths inside it are workspace-relative.
    pub diff: String,
    /// Byte length of `diff`.
    pub bytes: usize,
    /// Maximum number of diff bytes the gateway will return; larger diffs are an error
    /// (HTTP 413) rather than a truncated patch.
    pub limit: usize,
}

// ---------------------------------------------------------------------------
// File management: create file / create directory / rename / delete
// ---------------------------------------------------------------------------

/// Result of `POST /v1/workspace/rename`: the moved entry's old and new paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRename {
    /// Original workspace-relative path.
    pub from: String,
    /// New workspace-relative path.
    pub to: String,
    /// Kind of the moved entry (`file` or `directory`).
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
}

/// Result of `POST /v1/workspace/delete`: a permanent deletion receipt.
///
/// There is no recycle bin, checkpoint or undo behind this receipt: the gateway has already
/// removed the entry from disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDeletion {
    /// Workspace-relative path that was deleted.
    pub path: String,
    /// Kind of the deleted entry (`file` or `directory`).
    #[serde(rename = "type")]
    pub kind: WorkspaceEntryKind,
    /// Whether the deletion really happened; a successful gateway response is always `true`.
    pub deleted: bool,
}

/// Request body for `POST /v1/workspace/rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRenameRequest {
    /// Existing workspace-relative source path.
    pub from: String,
    /// Not-yet-existing workspace-relative target path.
    pub to: String,
}

/// Request body for `POST /v1/workspace/delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDeleteRequest {
    /// Workspace-relative path to delete permanently.
    pub path: String,
}

/// Endpoint URL for creating a new workspace text file (`/v1/workspace/file?path=`).
///
/// The relative path is appended as a single percent-encoded query value.
pub(crate) fn workspace_create_file_endpoint(config: &ClientConfig, path: &str) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "file"]);
    url.query_pairs_mut().append_pair("path", path);
    url
}

/// Serialize the JSON body for `POST /v1/workspace/file`.
pub(crate) fn workspace_create_file_body(content: &str) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(&WorkspaceWriteRequest {
        content: content.to_owned(),
    })
    .map_err(|_| ClientError::Config("failed to encode the workspace create request".to_owned()))
}

/// Endpoint URL for creating a new workspace directory (`/v1/workspace/directory?path=`).
pub(crate) fn workspace_directory_endpoint(config: &ClientConfig, path: &str) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "directory"]);
    url.query_pairs_mut().append_pair("path", path);
    url
}

/// Endpoint URL for renaming/moving a workspace entry (`/v1/workspace/rename`).
pub(crate) fn workspace_rename_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "workspace", "rename"])
}

/// Serialize the JSON body for `POST /v1/workspace/rename`.
pub(crate) fn workspace_rename_body(from: &str, to: &str) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(&WorkspaceRenameRequest {
        from: from.to_owned(),
        to: to.to_owned(),
    })
    .map_err(|_| ClientError::Config("failed to encode the workspace rename request".to_owned()))
}

/// Endpoint URL for permanently deleting a workspace entry (`/v1/workspace/delete`).
pub(crate) fn workspace_delete_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "workspace", "delete"])
}

/// Serialize the JSON body for `POST /v1/workspace/delete`.
pub(crate) fn workspace_delete_body(path: &str) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(&WorkspaceDeleteRequest {
        path: path.to_owned(),
    })
    .map_err(|_| ClientError::Config("failed to encode the workspace delete request".to_owned()))
}

fn invalid_created_workspace_file() -> ClientError {
    ClientError::InvalidResponse(
        "workspace file creation response does not match the contract".to_owned(),
    )
}

fn invalid_created_workspace_directory() -> ClientError {
    ClientError::InvalidResponse(
        "workspace directory creation response does not match the contract".to_owned(),
    )
}

fn invalid_workspace_rename() -> ClientError {
    ClientError::InvalidResponse("workspace rename response does not match the contract".to_owned())
}

fn invalid_workspace_deletion() -> ClientError {
    ClientError::InvalidResponse("workspace delete response does not match the contract".to_owned())
}

/// Parse a `POST /v1/workspace/file` response from the gateway envelope or a bare object.
///
/// Unlike the tolerant preview parser, this requires all four documented fields (`path`,
/// `content`, `bytes`, `limit`), a workspace-relative non-empty path, and `bytes` equal to
/// the actual content length, so a truncated or mismatched creation receipt is rejected as
/// [`ClientError::InvalidResponse`] rather than shown as a successful creation.
pub(crate) fn parse_created_workspace_file(value: Value) -> Result<WorkspaceFile, ClientError> {
    let payload = crate::protocol::unwrap_envelope(value)?;
    let Some(object) = payload.as_object() else {
        return Err(invalid_created_workspace_file());
    };
    if ["path", "content", "bytes", "limit"]
        .iter()
        .any(|key| !object.contains_key(*key))
    {
        return Err(invalid_created_workspace_file());
    }
    let file: WorkspaceFile =
        serde_json::from_value(payload).map_err(|_| invalid_created_workspace_file())?;
    if !is_workspace_relative_path(&file.path)
        || file.bytes != file.content.len()
        || file.limit < file.bytes
    {
        return Err(invalid_created_workspace_file());
    }
    Ok(file)
}

/// Parse a `POST /v1/workspace/directory` response into the created directory entry.
///
/// The response must describe a directory (`type = "directory"`), carry a non-empty
/// workspace-relative path whose final segment equals `name`, and omit a file size.
pub(crate) fn parse_created_workspace_directory(
    value: Value,
) -> Result<WorkspaceEntry, ClientError> {
    let payload = crate::protocol::unwrap_envelope(value)?;
    let entry: WorkspaceEntry =
        serde_json::from_value(payload).map_err(|_| invalid_created_workspace_directory())?;
    let name_matches =
        !entry.name.is_empty() && entry.path.rsplit('/').next() == Some(entry.name.as_str());
    if !is_workspace_relative_path(&entry.path)
        || !name_matches
        || entry.kind != WorkspaceEntryKind::Directory
        || entry.size.is_some()
    {
        return Err(invalid_created_workspace_directory());
    }
    Ok(entry)
}

/// Parse a `POST /v1/workspace/rename` response.
///
/// Both paths must be non-empty, workspace-relative and distinct, and the moved entry must
/// be a regular file or directory; anything else is [`ClientError::InvalidResponse`].
pub(crate) fn parse_workspace_rename(value: Value) -> Result<WorkspaceRename, ClientError> {
    let payload = crate::protocol::unwrap_envelope(value)?;
    let rename: WorkspaceRename =
        serde_json::from_value(payload).map_err(|_| invalid_workspace_rename())?;
    let kind_ok = matches!(
        rename.kind,
        WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
    );
    if !kind_ok
        || !is_workspace_relative_path(&rename.from)
        || !is_workspace_relative_path(&rename.to)
        || rename.from == rename.to
    {
        return Err(invalid_workspace_rename());
    }
    Ok(rename)
}

/// Parse a `POST /v1/workspace/delete` response.
///
/// A successful receipt must confirm the deletion (`deleted = true`), name a non-empty
/// workspace-relative path and identify a regular file or directory. Nothing less is
/// treated as a successful permanent deletion.
pub(crate) fn parse_workspace_deletion(value: Value) -> Result<WorkspaceDeletion, ClientError> {
    let payload = crate::protocol::unwrap_envelope(value)?;
    let deletion: WorkspaceDeletion =
        serde_json::from_value(payload).map_err(|_| invalid_workspace_deletion())?;
    let kind_ok = matches!(
        deletion.kind,
        WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
    );
    if !kind_ok || !deletion.deleted || !is_workspace_relative_path(&deletion.path) {
        return Err(invalid_workspace_deletion());
    }
    Ok(deletion)
}

/// Whether `path` is a non-empty workspace-relative path that cannot name a host location.
///
/// Absolute paths (including drive-prefixed Windows paths, `\\server` and `/`), NUL/line
/// breaks, and any `..` segment are rejected. The gateway remains the authority on which
/// paths exist inside the workspace.
fn is_workspace_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(['\0', '\r', '\n'])
    {
        return false;
    }
    let mut chars = path.chars();
    if matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    ) {
        return false;
    }
    !path.split(['/', '\\']).any(|segment| segment == "..")
}
