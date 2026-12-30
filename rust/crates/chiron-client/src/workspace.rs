//! DTOs for the authenticated workspace tree / preview API.
//!
//! The gateway exposes a read-only view of the deployment-configured workspace:
//! `GET /v1/workspace/tree` (directory listing) and `GET /v1/workspace/file` (UTF-8 text
//! preview). All paths are workspace-relative; the gateway rejects absolute paths, `..`,
//! symlink escapes, oversized files, and binary/non-UTF-8 content. The client sends the path
//! only as a query value; the server is the authority on what is inside the workspace.

use serde::{Deserialize, Serialize};

/// Default maximum depth accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_DEFAULT_DEPTH: u32 = 1;
/// Maximum depth accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_MAX_DEPTH: u32 = 3;
/// Default number of entries accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_DEFAULT_LIMIT: u32 = 100;
/// Maximum number of entries accepted by the gateway tree endpoint.
pub const WORKSPACE_TREE_MAX_LIMIT: u32 = 500;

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
